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
use std::time::{Duration, Instant};

use crate::backend::EcBackend;
use crate::board::{
    BoardProfile, DownThresholdMode, FanModeValues, RpmFormula, SecondaryFanConfig, ShiftModeValues,
};
use crate::error::Result;
use msi_ec_protocol::{OptionalFeature, OptionalFeatureTestReport};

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
/// Alternate battery charge-limit register used by some MSI EC layouts.
pub const ALT_CHARGE_LIMIT_REG: u8 = 0xEF;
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
/// How long the Cooler Boost RPM-formula pulse holds on real hardware before
/// sampling the tachometers (fans need several seconds to spin up). Tests
/// pass `Duration::ZERO` to [`run_rpm_formula_pulse`] instead.
pub const RPM_PULSE_DURATION: Duration = Duration::from_millis(4000);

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
/// Structured failure or anomaly recorded during probing or onboarding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeEvent {
    pub step: String,
    pub operation: String,
    pub register: Option<u8>,
    pub detail: String,
    pub reverted: Option<bool>,
    pub readback: Option<u8>,
}

/// Per-offset read error recorded during [`dump_ec_ram`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcReadError {
    pub reg: u8,
    pub detail: String,
    pub elapsed_ms: u32,
}

/// Bounded 256-byte (`0x00..=0xFF`) EC RAM snapshot with volatile-byte tracking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EcDump {
    /// Up to 256 entries (`None` when the offset failed to read).
    pub bytes: Vec<Option<u8>>,
    pub errors: Vec<EcReadError>,
    /// Offsets whose value changed between baseline passes.
    pub volatile_regs: Vec<u8>,
    pub aborted_at: Option<(u8, String)>,
    pub passes: u8,
}

/// Result of [`run_rpm_formula_pulse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpmPulseResult {
    pub detected_formula: Option<RpmFormula>,
    pub ambiguous: bool,
    pub cpu_raw_before: u16,
    pub cpu_raw_during: u16,
    pub gpu_raw_before: Option<u16>,
    pub gpu_raw_during: Option<u16>,
    pub pulse_diff: Vec<(u8, u8, u8)>,
    pub events: Vec<ProbeEvent>,
}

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
    pub events: Vec<ProbeEvent>,
    pub ec_dump: Option<EcDump>,
    /// Non-volatile EC offsets `(reg, before, during)` that changed during the RPM pulse.
    pub pulse_diff: Vec<(u8, u8, u8)>,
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
        events: Vec::new(),
        ec_dump: None,
        pulse_diff: Vec::new(),
    })
}

/// Reads a bounded 256-byte (`0x00..=0xFF`) EC RAM dump across `passes` passes
/// (default `3`, `pass_delay` ~200 ms) to identify volatile registers.
///
/// Each offset is retried at most once; the dump aborts early after
/// `max_consecutive_errors` consecutive failures or once `budget` elapses.
pub fn dump_ec_ram<B: EcBackend + ?Sized>(
    backend: &B,
    passes: u8,
    pass_delay: Duration,
    max_consecutive_errors: u8,
    budget: Duration,
) -> EcDump {
    let passes = passes.max(1);
    let max_consec = max_consecutive_errors.max(1);
    let started = Instant::now();
    let mut first_pass: Vec<Option<u8>> = Vec::with_capacity(256);
    let mut errors: Vec<EcReadError> = Vec::new();
    let mut volatile_regs: Vec<u8> = Vec::new();
    let mut aborted_at: Option<(u8, String)> = None;
    let mut consecutive_errors: u8 = 0;

    'outer: for pass in 0..passes {
        if pass > 0 && !pass_delay.is_zero() {
            thread::sleep(pass_delay);
        }
        for reg in 0u8..=255 {
            if started.elapsed() >= budget {
                aborted_at = Some((reg, format!("time budget {:?} exceeded", budget)));
                break 'outer;
            }
            let t0 = Instant::now();
            let res = backend.read_byte(reg).or_else(|_| backend.read_byte(reg));
            let elapsed_ms = u32::try_from(t0.elapsed().as_millis()).unwrap_or(u32::MAX);
            match res {
                Ok(val) => {
                    consecutive_errors = 0;
                    if pass == 0 {
                        first_pass.push(Some(val));
                    } else if let Some(Some(prev)) = first_pass.get(usize::from(reg)) {
                        if *prev != val && !volatile_regs.contains(&reg) {
                            volatile_regs.push(reg);
                        }
                    }
                }
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if pass == 0 {
                        first_pass.push(None);
                    }
                    errors.push(EcReadError {
                        reg,
                        detail: e.to_string(),
                        elapsed_ms,
                    });
                    if consecutive_errors >= max_consec {
                        aborted_at = Some((
                            reg,
                            format!("{max_consec} consecutive read errors (last: {e})"),
                        ));
                        break 'outer;
                    }
                }
            }
        }
    }

    volatile_regs.sort_unstable();
    EcDump {
        bytes: first_pass,
        errors,
        volatile_regs,
        aborted_at,
        passes,
    }
}

fn read_u16_be<B: EcBackend + ?Sized>(backend: &B, hi: u8, lo: u8) -> Result<u16> {
    let h = backend.read_byte(hi)?;
    let l = backend.read_byte(lo)?;
    Ok(u16::from_be_bytes([h, l]))
}

/// Briefly pulses Cooler Boost (`0x98 |= 0x80`) to detect whether the board's
/// tachometers use `period_divisor` (raw drops as fan speeds up) or
/// `linear_factor` (raw rises), and optionally diffs EC RAM against `baseline`.
pub fn run_rpm_formula_pulse<B: EcBackend + ?Sized>(
    backend: &B,
    baseline: Option<&EcDump>,
    pulse_duration: Duration,
) -> RpmPulseResult {
    let mut events = Vec::new();
    let orig_cb = match backend.read_byte(COOLER_BOOST_REG) {
        Ok(v) => v,
        Err(e) => {
            events.push(ProbeEvent {
                step: "rpm_pulse".into(),
                operation: "read_cooler_boost".into(),
                register: Some(COOLER_BOOST_REG),
                detail: e.to_string(),
                reverted: None,
                readback: None,
            });
            return RpmPulseResult {
                detected_formula: None,
                ambiguous: true,
                cpu_raw_before: 0,
                cpu_raw_during: 0,
                gpu_raw_before: None,
                gpu_raw_during: None,
                pulse_diff: Vec::new(),
                events,
            };
        }
    };

    let cpu_raw_before = read_u16_be(backend, CPU_BANK.rpm_high, CPU_BANK.rpm_low).unwrap_or(0);
    let gpu_raw_before = read_u16_be(backend, GPU_BANK.rpm_high, GPU_BANK.rpm_low).ok();

    let mut guard = RestoreGuard {
        backend,
        saved: vec![(COOLER_BOOST_REG, orig_cb)],
    };

    if let Err(e) = guard.backend.write_byte(COOLER_BOOST_REG, orig_cb | 0x80) {
        events.push(ProbeEvent {
            step: "rpm_pulse".into(),
            operation: "enable_cooler_boost".into(),
            register: Some(COOLER_BOOST_REG),
            detail: e.to_string(),
            reverted: Some(true),
            readback: None,
        });
        return RpmPulseResult {
            detected_formula: None,
            ambiguous: true,
            cpu_raw_before,
            cpu_raw_during: cpu_raw_before,
            gpu_raw_before,
            gpu_raw_during: gpu_raw_before,
            pulse_diff: Vec::new(),
            events,
        };
    }

    if !pulse_duration.is_zero() {
        thread::sleep(pulse_duration);
    }

    let cpu_raw_during =
        read_u16_be(guard.backend, CPU_BANK.rpm_high, CPU_BANK.rpm_low).unwrap_or(cpu_raw_before);
    let gpu_raw_during = read_u16_be(guard.backend, GPU_BANK.rpm_high, GPU_BANK.rpm_low).ok();

    let pulse_diff = if let Some(base) = baseline {
        let during_dump = dump_ec_ram(guard.backend, 1, Duration::ZERO, 8, Duration::from_secs(5));
        let mut diff = Vec::new();
        for (idx, (b, d)) in base.bytes.iter().zip(during_dump.bytes.iter()).enumerate() {
            let reg = idx as u8;
            if base.volatile_regs.contains(&reg) {
                continue;
            }
            if let (Some(bv), Some(dv)) = (b, d) {
                if bv != dv {
                    diff.push((reg, *bv, *dv));
                }
            }
        }
        diff
    } else {
        Vec::new()
    };

    // Restore explicitly and disarm the guard only once the read-back
    // confirms the original byte; otherwise its `Drop` retries the restore.
    let restore_failure = match guard.backend.write_byte(COOLER_BOOST_REG, orig_cb) {
        Err(e) => Some((e.to_string(), None)),
        Ok(()) => match guard.backend.read_byte(COOLER_BOOST_REG) {
            Ok(rb) if rb == orig_cb => {
                guard.saved.clear();
                None
            }
            Ok(rb) => Some((
                format!("readback 0x{rb:02X} != original 0x{orig_cb:02X}"),
                Some(rb),
            )),
            Err(e) => Some((format!("restore read-back failed: {e}"), None)),
        },
    };
    if let Some((detail, readback)) = restore_failure {
        events.push(ProbeEvent {
            step: "rpm_pulse".into(),
            operation: "restore_cooler_boost".into(),
            register: Some(COOLER_BOOST_REG),
            detail: format!("{detail}; restore guard retries on drop"),
            reverted: Some(false),
            readback,
        });
    }
    drop(guard);

    let (detected_formula, ambiguous) = classify_rpm_pulse(cpu_raw_before, cpu_raw_during);
    if ambiguous {
        events.push(ProbeEvent {
            step: "rpm_pulse".into(),
            operation: "classify_rpm_formula".into(),
            register: Some(CPU_BANK.rpm_high),
            detail: format!(
                "ambiguous tach response (before=0x{cpu_raw_before:04X}, during=0x{cpu_raw_during:04X})"
            ),
            reverted: Some(true),
            readback: None,
        });
    }

    RpmPulseResult {
        detected_formula,
        ambiguous,
        cpu_raw_before,
        cpu_raw_during,
        gpu_raw_before,
        gpu_raw_during,
        pulse_diff,
        events,
    }
}

fn classify_rpm_pulse(before: u16, during: u16) -> (Option<RpmFormula>, bool) {
    if during == 0 {
        return (None, true);
    }
    if before == 0 {
        let period_rpm = DEFAULT_RPM_MULTIPLIER / u32::from(during);
        if (1500..=7000).contains(&period_rpm) {
            return (Some(RpmFormula::PeriodDivisor), false);
        }
        if (1500..=7000).contains(&u32::from(during)) {
            return (Some(RpmFormula::LinearFactor), false);
        }
        return (None, true);
    }
    // Period registers drop when the fan speeds up; linear-factor registers rise.
    if during + 10 < before {
        let period_rpm = DEFAULT_RPM_MULTIPLIER / u32::from(during);
        if (1200..=8000).contains(&period_rpm) {
            return (Some(RpmFormula::PeriodDivisor), false);
        }
    }
    if during > before + 10 {
        return (Some(RpmFormula::LinearFactor), false);
    }
    (None, true)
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

pub fn run_probe_with_write_check_timed<B: EcBackend + ?Sized>(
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
// Optional features (Phase 2.5: opt-in verification on draft boards)
// ---------------------------------------------------------------------------

/// Read-only optional-feature candidates detected on the live EC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OptionalCandidates {
    /// [`CHARGE_LIMIT_REG`] or [`ALT_CHARGE_LIMIT_REG`]; `None` when neither
    /// (or, ambiguously, both) holds a plausible charge-limit byte.
    pub charge_limit_reg: Option<u8>,
    /// [`KEYBOARD_BACKLIGHT_REG`] holds `0x80..=0x83`.
    pub keyboard_backlight_candidate: bool,
    /// [`FN_SWAP_REG`] reads successfully and is not `0xFF`.
    pub fn_swap_candidate: bool,
}

/// `0x80 | pct` with bit 7 set and `pct` in `10..=100` (`0x8A..=0xE4`).
pub fn looks_like_charge_limit(v: u8) -> bool {
    (0x8A..=0xE4).contains(&v)
}

fn looks_like_keyboard_backlight(v: u8) -> bool {
    (0x80..=0x83).contains(&v)
}

fn looks_like_fn_swap(v: u8) -> bool {
    v != 0xFF
}

/// Picks the charge-limit register; `None` if neither or both look plausible
/// (ambiguity guard: never guess between two candidates).
fn pick_charge_limit_reg(primary: Option<u8>, alt: Option<u8>) -> Option<u8> {
    let p = primary.is_some_and(looks_like_charge_limit);
    let a = alt.is_some_and(looks_like_charge_limit);
    match (p, a) {
        (true, false) => Some(CHARGE_LIMIT_REG),
        (false, true) => Some(ALT_CHARGE_LIMIT_REG),
        _ => None,
    }
}

/// Passive optional-feature detection. Never writes; read errors count as
/// "not a candidate".
pub fn detect_optional_candidates<B: EcBackend + ?Sized>(b: &B) -> OptionalCandidates {
    let read = |reg: u8| b.read_byte(reg).ok();
    OptionalCandidates {
        charge_limit_reg: pick_charge_limit_reg(read(CHARGE_LIMIT_REG), read(ALT_CHARGE_LIMIT_REG)),
        keyboard_backlight_candidate: read(KEYBOARD_BACKLIGHT_REG)
            .is_some_and(looks_like_keyboard_backlight),
        fn_swap_candidate: read(FN_SWAP_REG).is_some_and(looks_like_fn_swap),
    }
}

/// Reversible write test of one optional feature register.
///
/// Runs the passive check first; a non-candidate returns
/// `passive_candidate: false` without writing anything. Otherwise writes a
/// test value, holds it for `hold` (charge limit: 20 ms unless `hold` is
/// zero), reads it back, then restores the original byte. A [`RestoreGuard`]
/// stays armed until the restore is confirmed by read-back, so any error or
/// panic in between still writes the original byte back.
///
/// * Charge limit: `0xD0` (80 %), or `0xBC` (60 %) if already at 80 %.
/// * Keyboard backlight: `0x83` (level 3), or `0x81` if already at level 3.
/// * Fn swap: flips only bit 4 (`orig ^ 0x10`); the read-back confirms the
///   other seven bits were preserved.
pub fn test_optional_feature<B: EcBackend + ?Sized>(
    b: &B,
    feature: OptionalFeature,
    hold: Duration,
) -> Result<OptionalFeatureTestReport> {
    let (reg, original, candidate) = match feature {
        OptionalFeature::ChargeLimit => {
            let primary = b.read_byte(CHARGE_LIMIT_REG)?;
            let alt = b.read_byte(ALT_CHARGE_LIMIT_REG)?;
            match pick_charge_limit_reg(Some(primary), Some(alt)) {
                Some(ALT_CHARGE_LIMIT_REG) => (ALT_CHARGE_LIMIT_REG, alt, true),
                Some(r) => (r, primary, true),
                None => (CHARGE_LIMIT_REG, primary, false),
            }
        }
        OptionalFeature::KeyboardBacklight => {
            let v = b.read_byte(KEYBOARD_BACKLIGHT_REG)?;
            (KEYBOARD_BACKLIGHT_REG, v, looks_like_keyboard_backlight(v))
        }
        OptionalFeature::FnSwap => {
            let v = b.read_byte(FN_SWAP_REG)?;
            (FN_SWAP_REG, v, looks_like_fn_swap(v))
        }
    };

    if !candidate {
        let note = match feature {
            OptionalFeature::ChargeLimit => format!(
                "passive check failed: 0x{CHARGE_LIMIT_REG:02X} / 0x{ALT_CHARGE_LIMIT_REG:02X} \
                 do not hold exactly one plausible charge-limit byte (0x8A..=0xE4); nothing written"
            ),
            OptionalFeature::KeyboardBacklight => format!(
                "passive check failed: 0x{reg:02X} holds 0x{original:02X}, outside 0x80..=0x83; \
                 nothing written"
            ),
            OptionalFeature::FnSwap => format!(
                "passive check failed: 0x{reg:02X} reads 0xFF (unimplemented); nothing written"
            ),
        };
        return Ok(OptionalFeatureTestReport {
            feature,
            reg,
            original,
            test_value: original,
            read_back: original,
            restored_value: original,
            passive_candidate: false,
            writable: false,
            restored: true,
            note,
        });
    }

    let (test_value, settle) = match feature {
        OptionalFeature::ChargeLimit => (
            if original == 0xD0 { 0xBC } else { 0xD0 },
            if hold.is_zero() {
                Duration::ZERO
            } else {
                Duration::from_millis(20)
            },
        ),
        OptionalFeature::KeyboardBacklight => (if original == 0x83 { 0x81 } else { 0x83 }, hold),
        OptionalFeature::FnSwap => (original ^ 0x10, hold),
    };

    // Armed before the first write: any failure below restores `original`.
    let mut guard = RestoreGuard {
        backend: b,
        saved: vec![(reg, original)],
    };
    guard.backend.write_byte(reg, test_value)?;
    if !settle.is_zero() {
        thread::sleep(settle);
    }
    let read_back = guard.backend.read_byte(reg)?;
    guard.backend.write_byte(reg, original)?;
    if !hold.is_zero() {
        thread::sleep(WRITE_SETTLE);
    }
    let mut restored_value = guard.backend.read_byte(reg)?;
    let first_restore_ok = restored_value == original;
    if first_restore_ok {
        // Restore confirmed: disarm.
        guard.saved.clear();
    }
    // Still armed on a mismatched read-back: `Drop` retries the restore.
    drop(guard);
    if !first_restore_ok {
        if let Ok(v) = b.read_byte(reg) {
            restored_value = v;
        }
    }

    let writable = read_back == test_value;
    let restored = restored_value == original;
    let mut note = format!(
        "0x{reg:02X}: wrote 0x{test_value:02X}, read back 0x{read_back:02X} ({}); \
         restored 0x{original:02X}, read back 0x{restored_value:02X} ({})",
        if writable { "ok" } else { "mismatch" },
        if restored { "ok" } else { "MISMATCH" },
    );
    if feature == OptionalFeature::FnSwap && writable {
        note.push_str("; only bit 4 changed, other bits preserved");
    }
    if !first_restore_ok {
        note.push_str("; restore guard retried the restore");
    }
    Ok(OptionalFeatureTestReport {
        feature,
        reg,
        original,
        test_value,
        read_back,
        restored_value,
        passive_candidate: true,
        writable,
        restored,
        note,
    })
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

        if !self.events.is_empty() {
            let _ = writeln!(m, "\n### Failures & Anomalies\n");
            let _ = writeln!(
                m,
                "| Step | Operation | Register | Detail | Reverted | Readback |\n|---|---|---|---|---|---|"
            );
            for ev in &self.events {
                let reg = ev.register.map(hex).unwrap_or_else(|| "—".to_owned());
                let rev = match ev.reverted {
                    Some(true) => "yes",
                    Some(false) => "no",
                    None => "—",
                };
                let rb = ev.readback.map(hex).unwrap_or_else(|| "—".to_owned());
                let _ = writeln!(
                    m,
                    "| {} | {} | `{}` | {} | {} | {} |",
                    ev.step.replace('|', "\\|"),
                    ev.operation.replace('|', "\\|"),
                    reg,
                    ev.detail.replace('|', "\\|"),
                    rev,
                    rb,
                );
            }
        }

        if !self.notes.is_empty() {
            let _ = writeln!(m, "\n### Notes\n");
            for n in &self.notes {
                let _ = writeln!(m, "- {n}");
            }
        }

        if let Some(dump) = &self.ec_dump {
            let _ = writeln!(
                m,
                "\n<details><summary>Full EC RAM dump (0x00..=0xFF, {} pass(es))</summary>\n",
                dump.passes
            );
            let _ = writeln!(m, "```text");
            let _ = writeln!(m, "     00 01 02 03 04 05 06 07 08 09 0A 0B 0C 0D 0E 0F");
            for row in 0..16usize {
                let _ = write!(m, "{:02X}: ", row * 16);
                for col in 0..16usize {
                    let idx = row * 16 + col;
                    match dump.bytes.get(idx).copied().flatten() {
                        Some(b) => {
                            let _ = write!(m, " {b:02X}");
                        }
                        None => {
                            let _ = write!(m, " ??");
                        }
                    }
                }
                let _ = writeln!(m);
            }
            let _ = writeln!(m, "```");
            if let Some((reg, reason)) = &dump.aborted_at {
                let _ = writeln!(m, "\n- **Dump aborted at `{}`:** {reason}", hex(*reg));
            }
            if !dump.volatile_regs.is_empty() {
                let list: Vec<String> = dump.volatile_regs.iter().map(|r| hex(*r)).collect();
                let _ = writeln!(m, "- **Volatile registers:** {}", list.join(", "));
            }
            if !dump.errors.is_empty() {
                let _ = writeln!(m, "- **Read errors ({}):**", dump.errors.len());
                for err in dump.errors.iter().take(16) {
                    let _ = writeln!(
                        m,
                        "  - `{}` ({} ms): {}",
                        hex(err.reg),
                        err.elapsed_ms,
                        err.detail
                    );
                }
            }
            if !self.pulse_diff.is_empty() {
                let _ = writeln!(m, "- **Cooler Boost pulse diff (non-volatile):**");
                for (reg, before, during) in &self.pulse_diff {
                    let _ = writeln!(
                        m,
                        "  - `{}`: `{}` -> `{}`",
                        hex(*reg),
                        hex(*before),
                        hex(*during)
                    );
                }
            }
            let _ = writeln!(m, "\n</details>");
        }

        let _ = writeln!(
            m,
            "\n<details><summary>Draft <code>boards/{}.toml</code></summary>\n\n```toml\n{}```\n\n</details>",
            self.slug(),
            self.to_draft_toml()
        );
        m
    }

    /// Whether the probed Shift (`0xD2`) and fan mode (`0xD4`) registers hold
    /// recognised MSI-default values, i.e. the board plausibly uses the
    /// standard register layout [`Self::build_conservative_profile`] assumes.
    pub fn layout_defaults_ok(&self) -> bool {
        DEFAULT_SHIFT.contains(&self.controls.shift)
            && DEFAULT_FAN_MODES.contains(&self.controls.fan_mode)
    }

    /// Builds a conservative, exact-firmware-pinned [`BoardProfile`] for Trial Mode
    /// and `boards/drafts/`. Optional features (`charge_limit`, `keyboard_backlight`,
    /// `fn_swap`) are left `None` and 2-fan GPU banks use telemetry-only (shared curve).
    pub fn build_conservative_profile(
        &self,
        gpu_fan: bool,
        rpm_formula: RpmFormula,
    ) -> Result<BoardProfile> {
        let board_id = if self.board_id().is_empty() || self.board_id() == "unknown" {
            "MS-DRAFT".to_owned()
        } else {
            self.board_id()
        };
        let fw_pin = if self.firmware.trim().is_empty() {
            "UNKNOWN-FW".to_owned()
        } else {
            self.firmware.trim().to_owned()
        };
        let profile = BoardProfile {
            board_id,
            model: self.model(),
            firmware_prefixes: vec![fw_pin],
            fan_count: if gpu_fan { 2 } else { 1 },
            cpu_temp_reg: CPU_BANK.temp,
            cpu_fan_pct_reg: CPU_BANK.pct,
            fan_rpm_high_reg: CPU_BANK.rpm_high,
            fan_rpm_low_reg: CPU_BANK.rpm_low,
            rpm_formula,
            // LinearFactor computes `raw * multiplier`; `classify_rpm_pulse`
            // only picks LinearFactor when the raw tach value already reads
            // as RPM (1500..=7000 or rising with fan speed), so 1 is the
            // matching multiplier.
            rpm_multiplier: match rpm_formula {
                RpmFormula::PeriodDivisor => DEFAULT_RPM_MULTIPLIER,
                RpmFormula::LinearFactor => 1,
            },
            up_threshold_regs: CPU_BANK.up,
            down_threshold_regs: CPU_BANK.down,
            down_threshold_mode: self
                .down_threshold_mode
                .unwrap_or(DownThresholdMode::Offset),
            curve_speed_regs: CPU_BANK.speeds,
            min_speed: 0,
            max_speed: 150,
            shift_mode_reg: SHIFT_REG,
            fan_mode_reg: FAN_MODE_REG,
            cooler_boost_reg: COOLER_BOOST_REG,
            cooler_boost_mask: 0x80,
            shift_modes: ShiftModeValues {
                max_battery: DEFAULT_SHIFT[0],
                silent: DEFAULT_SHIFT[1],
                balanced: DEFAULT_SHIFT[2],
                high_performance: DEFAULT_SHIFT[3],
            },
            fan_modes: FanModeValues {
                auto: DEFAULT_FAN_MODES[0],
                silent: DEFAULT_FAN_MODES[1],
                basic: DEFAULT_FAN_MODES[2],
                advanced: DEFAULT_FAN_MODES[3],
            },
            charge_limit: None,
            keyboard_backlight: None,
            fn_swap: None,
            webcam: None,
            usb_share: None,
            gpu_fan: if gpu_fan {
                Some(SecondaryFanConfig {
                    temp_reg: GPU_BANK.temp,
                    fan_pct_reg: GPU_BANK.pct,
                    rpm_high_reg: GPU_BANK.rpm_high,
                    rpm_low_reg: GPU_BANK.rpm_low,
                    rpm_formula,
                    rpm_multiplier: match rpm_formula {
                        RpmFormula::PeriodDivisor => DEFAULT_RPM_MULTIPLIER,
                        RpmFormula::LinearFactor => 1,
                    },
                    up_threshold_regs: None,
                    down_threshold_regs: None,
                    curve_speed_regs: None,
                    min_speed: 0,
                    max_speed: 150,
                })
            } else {
                None
            },
        };
        profile.validate()?;
        Ok(profile)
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

    #[test]
    fn ec_dump_records_errors_and_aborts_on_consecutive_failures() {
        struct FailRangeBackend {
            inner: MockEcBackend,
        }
        impl EcBackend for FailRangeBackend {
            fn read_firmware_version(&self) -> Result<String> {
                self.inner.read_firmware_version()
            }
            fn read_byte(&self, reg: u8) -> Result<u8> {
                if (0x10..=0x20).contains(&reg) {
                    Err(EcError::Backend("bad offset".into()))
                } else {
                    self.inner.read_byte(reg)
                }
            }
            fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
                self.inner.write_byte(reg, val)
            }
        }
        let b = FailRangeBackend {
            inner: ms_14c4_mock(),
        };
        let d = dump_ec_ram(&b, 1, Duration::ZERO, 8, Duration::from_secs(5));
        assert_eq!(d.aborted_at.as_ref().map(|(r, _)| *r), Some(0x17));
        assert_eq!(d.errors.len(), 8);
        assert!(d.bytes[0x10].is_none());
        assert!(d.bytes[0x00].is_some());
    }

    #[test]
    fn conservative_profile_pins_exact_firmware_and_disables_optional_features() {
        let m = gaming_mock();
        let mut r = run_probe_readonly(&m, smbios("MS-17S1", "Raider GE78HX")).unwrap();
        let p = r
            .build_conservative_profile(true, RpmFormula::PeriodDivisor)
            .unwrap();
        assert_eq!(p.firmware_prefixes, vec![r.firmware.clone()]);
        assert_eq!(p.fan_count, 2);
        assert!(p.charge_limit.is_none());
        assert!(p.keyboard_backlight.is_none());
        assert!(p.fn_swap.is_none());
        assert!(p.gpu_fan.is_some_and(|g| !g.has_curve_regs()));

        r.events.push(ProbeEvent {
            step: "trial".into(),
            operation: "auto_revert".into(),
            register: Some(0x98),
            detail: "rpm 0 at 85C".into(),
            reverted: Some(true),
            readback: Some(0x02),
        });
        r.ec_dump = Some(dump_ec_ram(
            &m,
            2,
            Duration::ZERO,
            8,
            Duration::from_secs(5),
        ));
        let md = r.to_markdown_report();
        assert!(md.contains("### Failures & Anomalies"));
        assert!(md.contains("rpm 0 at 85C"));
        assert!(md.contains("Full EC RAM dump"));
    }

    #[test]
    fn rpm_formula_pulse_detects_period_and_linear_and_restores_cb() {
        struct TachMock {
            inner: MockEcBackend,
            linear: bool,
        }
        impl EcBackend for TachMock {
            fn read_firmware_version(&self) -> Result<String> {
                self.inner.read_firmware_version()
            }
            fn read_byte(&self, reg: u8) -> Result<u8> {
                let cb_on = (self.inner.peek(COOLER_BOOST_REG) & 0x80) != 0;
                if reg == CPU_BANK.rpm_high || reg == CPU_BANK.rpm_low {
                    let val: u16 = match (self.linear, cb_on) {
                        (false, false) => 200, // ~2390 RPM
                        (false, true) => 85,   // ~5623 RPM (period drops)
                        (true, false) => 2000,
                        (true, true) => 5500, // linear rises
                    };
                    let bytes = val.to_be_bytes();
                    return Ok(if reg == CPU_BANK.rpm_high {
                        bytes[0]
                    } else {
                        bytes[1]
                    });
                }
                self.inner.read_byte(reg)
            }
            fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
                self.inner.write_byte(reg, val)
            }
        }

        let p = TachMock {
            inner: ms_14c4_mock(),
            linear: false,
        };
        let res_p = run_rpm_formula_pulse(&p, None, Duration::ZERO);
        assert_eq!(res_p.detected_formula, Some(RpmFormula::PeriodDivisor));
        assert!(!res_p.ambiguous);
        assert_eq!(p.inner.peek(COOLER_BOOST_REG) & 0x80, 0);

        let l = TachMock {
            inner: ms_14c4_mock(),
            linear: true,
        };
        let res_l = run_rpm_formula_pulse(&l, None, Duration::ZERO);
        assert_eq!(res_l.detected_formula, Some(RpmFormula::LinearFactor));
        assert!(!res_l.ambiguous);
        assert_eq!(l.inner.peek(COOLER_BOOST_REG) & 0x80, 0);

        // The LinearFactor profile decodes the detected raw value as RPM.
        let r = run_probe_readonly(&l, smbios("MS-14C4", "Prestige 14Evo A11M")).unwrap();
        let prof = r
            .build_conservative_profile(false, RpmFormula::LinearFactor)
            .unwrap();
        assert_eq!(
            prof.rpm_formula
                .compute(prof.rpm_multiplier, res_l.cpu_raw_during),
            5500
        );
    }

    #[test]
    fn rpm_pulse_guard_stays_armed_until_restore_is_confirmed() {
        /// Fails the first Cooler Boost restore write (the 2nd CB write).
        use std::sync::atomic::{AtomicU8, Ordering};
        struct FlakyRestore {
            inner: MockEcBackend,
            cb_writes: AtomicU8,
        }
        impl EcBackend for FlakyRestore {
            fn read_firmware_version(&self) -> Result<String> {
                self.inner.read_firmware_version()
            }
            fn read_byte(&self, reg: u8) -> Result<u8> {
                self.inner.read_byte(reg)
            }
            fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
                if reg == COOLER_BOOST_REG {
                    let n = self.cb_writes.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 2 {
                        return Err(EcError::Backend("injected restore failure".into()));
                    }
                }
                self.inner.write_byte(reg, val)
            }
        }
        let b = FlakyRestore {
            inner: ms_14c4_mock(),
            cb_writes: AtomicU8::new(0),
        };
        let orig = b.inner.peek(COOLER_BOOST_REG);
        let res = run_rpm_formula_pulse(&b, None, Duration::ZERO);
        // The failed explicit restore left the guard armed; its drop retried.
        assert_eq!(b.cb_writes.load(Ordering::SeqCst), 3);
        assert_eq!(b.inner.peek(COOLER_BOOST_REG), orig);
        assert!(res
            .events
            .iter()
            .any(|e| e.operation == "restore_cooler_boost" && e.reverted == Some(false)));

        // A confirmed restore disarms the guard: exactly two CB writes.
        let ok = FlakyRestore {
            inner: ms_14c4_mock(),
            cb_writes: AtomicU8::new(10),
        };
        let res = run_rpm_formula_pulse(&ok, None, Duration::ZERO);
        assert_eq!(ok.cb_writes.load(Ordering::SeqCst), 12);
        assert!(!res
            .events
            .iter()
            .any(|e| e.operation == "restore_cooler_boost"));
    }

    #[test]
    fn layout_defaults_ok_requires_msi_default_shift_and_fan_mode() {
        let m = ms_14c4_mock();
        let r = run_probe_readonly(&m, smbios("MS-14C4", "x")).unwrap();
        assert!(r.layout_defaults_ok());
        m.poke(SHIFT_REG, 0x55);
        let r = run_probe_readonly(&m, smbios("MS-14C4", "x")).unwrap();
        assert!(!r.layout_defaults_ok());
        m.poke(SHIFT_REG, DEFAULT_SHIFT[2]);
        m.poke(FAN_MODE_REG, 0x00);
        let r = run_probe_readonly(&m, smbios("MS-14C4", "x")).unwrap();
        assert!(!r.layout_defaults_ok());
    }
}

#[cfg(test)]
mod optional_feature_tests {
    use super::*;
    use crate::backend::MockEcBackend;
    use crate::error::EcError;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn charge_limit_byte_range() {
        assert!(!looks_like_charge_limit(0x89));
        assert!(looks_like_charge_limit(0x8A));
        assert!(looks_like_charge_limit(0xBC));
        assert!(looks_like_charge_limit(0xE4));
        assert!(!looks_like_charge_limit(0xE5));
        assert!(!looks_like_charge_limit(0x3C));
        assert!(!looks_like_charge_limit(0xFF));
    }

    #[test]
    fn charge_limit_d7_vs_ef_ambiguity_guard() {
        let m = MockEcBackend::new("X");
        // Only 0xD7 plausible.
        m.poke(CHARGE_LIMIT_REG, 0xBC);
        m.poke(ALT_CHARGE_LIMIT_REG, 0x00);
        assert_eq!(
            detect_optional_candidates(&m).charge_limit_reg,
            Some(CHARGE_LIMIT_REG)
        );
        // Only 0xEF plausible.
        m.poke(CHARGE_LIMIT_REG, 0x00);
        m.poke(ALT_CHARGE_LIMIT_REG, 0xD0);
        assert_eq!(
            detect_optional_candidates(&m).charge_limit_reg,
            Some(ALT_CHARGE_LIMIT_REG)
        );
        // Neither.
        m.poke(ALT_CHARGE_LIMIT_REG, 0xFF);
        assert_eq!(detect_optional_candidates(&m).charge_limit_reg, None);
        // Both: ambiguous -> None, and the write test refuses to write.
        m.poke(CHARGE_LIMIT_REG, 0xBC);
        m.poke(ALT_CHARGE_LIMIT_REG, 0xE4);
        assert_eq!(detect_optional_candidates(&m).charge_limit_reg, None);
        let r = test_optional_feature(&m, OptionalFeature::ChargeLimit, Duration::ZERO).unwrap();
        assert!(!r.passive_candidate && !r.writable && r.restored);
        assert!(
            m.write_log().is_empty(),
            "ambiguous charge limit must not write"
        );
    }

    #[test]
    fn charge_limit_write_test_targets_detected_register() {
        let m = MockEcBackend::new("X");
        m.poke(CHARGE_LIMIT_REG, 0xBC);
        let r = test_optional_feature(&m, OptionalFeature::ChargeLimit, Duration::ZERO).unwrap();
        assert_eq!((r.reg, r.original, r.test_value), (0xD7, 0xBC, 0xD0));
        assert!(r.passive_candidate && r.writable && r.restored);
        assert_eq!(m.write_log(), vec![(0xD7, 0xD0), (0xD7, 0xBC)]);
        assert_eq!(m.peek(0xD7), 0xBC);

        // Already at 80 %: test with 60 % instead.
        let m = MockEcBackend::new("X");
        m.poke(ALT_CHARGE_LIMIT_REG, 0xD0);
        let r = test_optional_feature(&m, OptionalFeature::ChargeLimit, Duration::ZERO).unwrap();
        assert_eq!((r.reg, r.original, r.test_value), (0xEF, 0xD0, 0xBC));
        assert!(r.writable && r.restored);
        assert_eq!(m.write_log(), vec![(0xEF, 0xBC), (0xEF, 0xD0)]);
        assert_eq!(m.peek(0xD7), 0x00, "the other register is never touched");
    }

    #[test]
    fn keyboard_backlight_out_of_range_is_skipped() {
        for v in [0x00, 0x7F, 0x84, 0xFF] {
            let m = MockEcBackend::new("X");
            m.poke(KEYBOARD_BACKLIGHT_REG, v);
            assert!(!detect_optional_candidates(&m).keyboard_backlight_candidate);
            let r = test_optional_feature(&m, OptionalFeature::KeyboardBacklight, Duration::ZERO)
                .unwrap();
            assert!(
                !r.passive_candidate && !r.writable && r.restored,
                "{v:#04X}"
            );
            assert_eq!(r.reg, 0xD3);
            assert!(
                m.write_log().is_empty(),
                "0xD3 = {v:#04X} must not be written"
            );
        }
        // In range: tested and restored.
        for (orig, test) in [(0x80, 0x83), (0x83, 0x81)] {
            let m = MockEcBackend::new("X");
            m.poke(KEYBOARD_BACKLIGHT_REG, orig);
            assert!(detect_optional_candidates(&m).keyboard_backlight_candidate);
            let r = test_optional_feature(&m, OptionalFeature::KeyboardBacklight, Duration::ZERO)
                .unwrap();
            assert_eq!(r.test_value, test);
            assert!(r.passive_candidate && r.writable && r.restored);
            assert_eq!(m.peek(0xD3), orig);
        }
    }

    #[test]
    fn fn_swap_flips_only_bit_4_and_preserves_other_bits() {
        let m = MockEcBackend::new("X");
        m.poke(FN_SWAP_REG, 0xA5);
        assert!(detect_optional_candidates(&m).fn_swap_candidate);
        let r = test_optional_feature(&m, OptionalFeature::FnSwap, Duration::ZERO).unwrap();
        assert_eq!(r.reg, 0xE8);
        assert_eq!(r.test_value, 0xB5);
        assert_eq!(r.read_back, 0xB5);
        assert_eq!(r.test_value ^ r.original, 0x10, "exactly bit 4 differs");
        assert!(r.passive_candidate && r.writable && r.restored);
        assert_eq!(m.write_log(), vec![(0xE8, 0xB5), (0xE8, 0xA5)]);
        assert_eq!(m.peek(0xE8), 0xA5);

        // Firmware that ignores bit 4 fails the read-back check (and the
        // original byte is still restored).
        let m = MockEcBackend::new("X");
        m.poke(FN_SWAP_REG, 0x05);
        m.set_sticky_bits(FN_SWAP_REG, 0x10, 0x00);
        let r = test_optional_feature(&m, OptionalFeature::FnSwap, Duration::ZERO).unwrap();
        assert_eq!((r.test_value, r.read_back), (0x15, 0x05));
        assert!(!r.writable && r.restored);
        assert_eq!(m.peek(FN_SWAP_REG), 0x05);

        // 0xFF = unimplemented: no writes.
        let m = MockEcBackend::new("X");
        m.poke(FN_SWAP_REG, 0xFF);
        assert!(!detect_optional_candidates(&m).fn_swap_candidate);
        let r = test_optional_feature(&m, OptionalFeature::FnSwap, Duration::ZERO).unwrap();
        assert!(!r.passive_candidate);
        assert!(m.write_log().is_empty());
    }

    /// Fails exactly the `fail_at`-th write and silently drops the
    /// `drop_at`-th write (both 1-based).
    struct FailNthWrite {
        inner: MockEcBackend,
        writes: AtomicU32,
        fail_at: u32,
        drop_at: u32,
    }

    impl EcBackend for FailNthWrite {
        fn read_firmware_version(&self) -> Result<String> {
            self.inner.read_firmware_version()
        }
        fn read_byte(&self, reg: u8) -> Result<u8> {
            self.inner.read_byte(reg)
        }
        fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
            let n = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.fail_at {
                return Err(EcError::Backend(format!("injected failure on write #{n}")));
            }
            if n == self.drop_at {
                return Ok(());
            }
            self.inner.write_byte(reg, val)
        }
    }

    #[test]
    fn restore_guard_restores_original_when_explicit_restore_fails() {
        let b = FailNthWrite {
            inner: MockEcBackend::new("X"),
            writes: AtomicU32::new(0),
            fail_at: 2,
            drop_at: u32::MAX,
        };
        b.inner.poke(KEYBOARD_BACKLIGHT_REG, 0x81);
        // Write #1 (test value) succeeds, write #2 (explicit restore) fails.
        let err = test_optional_feature(&b, OptionalFeature::KeyboardBacklight, Duration::ZERO);
        assert!(err.is_err());
        // The armed guard wrote the original back on drop (write #3).
        assert_eq!(b.writes.load(Ordering::SeqCst), 3);
        assert_eq!(b.inner.peek(KEYBOARD_BACKLIGHT_REG), 0x81);
        assert_eq!(
            b.inner.write_log(),
            vec![
                (KEYBOARD_BACKLIGHT_REG, 0x83),
                (KEYBOARD_BACKLIGHT_REG, 0x81)
            ]
        );
    }

    #[test]
    fn restore_guard_disarms_after_confirmed_restore() {
        let m = MockEcBackend::new("X");
        m.poke(FN_SWAP_REG, 0x00);
        test_optional_feature(&m, OptionalFeature::FnSwap, Duration::ZERO).unwrap();
        // Exactly test + restore: no extra guard write.
        assert_eq!(m.write_log().len(), 2);
    }

    #[test]
    fn restore_guard_retries_on_mismatched_restore_readback() {
        let b = FailNthWrite {
            inner: MockEcBackend::new("X"),
            writes: AtomicU32::new(0),
            fail_at: u32::MAX,
            drop_at: 2,
        };
        b.inner.poke(CHARGE_LIMIT_REG, 0xBC);
        // Write #2 (explicit restore) is silently dropped: the restore
        // read-back still shows the test value, so the guard stays armed
        // and its `Drop` writes the original back (write #3).
        let r = test_optional_feature(&b, OptionalFeature::ChargeLimit, Duration::ZERO).unwrap();
        assert!(r.writable);
        assert_eq!(b.writes.load(Ordering::SeqCst), 3);
        assert!(r.restored, "{}", r.note);
        assert!(r.note.contains("restore guard retried"));
        assert_eq!(b.inner.peek(CHARGE_LIMIT_REG), 0xBC);
    }
}
