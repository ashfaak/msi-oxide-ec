//! Verified, serialized, rate-limited EC access on top of an [`EcBackend`].

use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use msi_ec_protocol::{
    FanMode, RegisterVerification, ShiftMode, TelemetrySnapshot, VerificationReceipt,
};
use tracing::{debug, warn};

use crate::backend::EcBackend;
use crate::board::{BoardProfile, RpmFormula, SecondaryFanConfig};
use crate::curve::FanCurve;
use crate::error::{EcError, Result};

/// Number of automatic re-writes after a read-back mismatch.
pub const MAX_WRITE_RETRIES: u8 = 1;

/// Timing knobs for [`EcController`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerConfig {
    /// Minimum gap between consecutive EC writes.
    pub min_write_spacing: Duration,
    /// Delay between a write and its verification read-back.
    pub settle_delay: Duration,
}

impl ControllerConfig {
    /// Real-hardware defaults: 15 ms between writes, 5 ms settle.
    pub const HARDWARE: Self = Self {
        min_write_spacing: Duration::from_millis(15),
        settle_delay: Duration::from_millis(5),
    };

    /// No delays at all; for unit tests against [`crate::MockEcBackend`].
    pub const IMMEDIATE: Self = Self {
        min_write_spacing: Duration::ZERO,
        settle_delay: Duration::ZERO,
    };
}

impl Default for ControllerConfig {
    fn default() -> Self {
        Self::HARDWARE
    }
}

/// EC state the caller expects; `None` fields are not tracked and skipped.
/// The hardware-preference fields are also skipped on boards whose profile
/// does not describe the feature.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpectedState {
    pub shift_mode: Option<ShiftMode>,
    pub fan_mode: Option<FanMode>,
    pub cooler_boost: Option<bool>,
    pub fan_curve: Option<FanCurve>,
    pub charge_limit_pct: Option<u8>,
    pub keyboard_backlight: Option<u8>,
    pub fn_swapped: Option<bool>,
    /// Second (GPU) fan curve; skipped on boards without separate GPU curve
    /// registers.
    pub gpu_fan_curve: Option<FanCurve>,
}

/// Live sensors of the second (GPU) fan bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFanTelemetry {
    /// `None` while the dGPU sleeps (see [`decode_gpu_temp`]).
    pub temp_c: Option<u8>,
    pub fan_pct: u8,
    pub fan_rpm: u16,
}

/// Decodes the GPU temperature register. A sleeping (powered-down) dGPU
/// reads `0x00` or `0xFF`; both mean "no reading" rather than a temperature.
pub fn decode_gpu_temp(raw: u8) -> Option<u8> {
    match raw {
        0x00 | 0xFF => None,
        t => Some(t),
    }
}

#[derive(Debug, Default)]
struct Inner {
    last_write: Option<Instant>,
    firmware: Option<String>,
    /// Last full byte seen at `cooler_boost_reg` (read or verified write);
    /// lets the emergency Cooler Boost ON path write without a read.
    last_cooler_boost_raw: Option<u8>,
}

/// Board-aware EC controller.
///
/// All register traffic goes through one internal [`Mutex`], so compound
/// operations (RMW, full curve writes) are atomic with respect to other
/// callers sharing the controller.
pub struct EcController<B: EcBackend> {
    backend: B,
    board: BoardProfile,
    config: ControllerConfig,
    inner: Mutex<Inner>,
}

impl<B: EcBackend> std::fmt::Debug for EcController<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EcController")
            .field("board", &self.board.board_id)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl<B: EcBackend> EcController<B> {
    /// Creates a controller with [`ControllerConfig::HARDWARE`] timing.
    pub fn new(backend: B, board: BoardProfile) -> Self {
        Self::with_config(backend, board, ControllerConfig::default())
    }

    pub fn with_config(backend: B, board: BoardProfile, config: ControllerConfig) -> Self {
        Self {
            backend,
            board,
            config,
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn board(&self) -> &BoardProfile {
        &self.board
    }

    pub fn config(&self) -> ControllerConfig {
        self.config
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Inner holds only timing/caching state; recovering from poison is safe.
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    // -- firmware ------------------------------------------------------------

    /// Reads the firmware string (cached after the first successful read).
    pub fn firmware_version(&self) -> Result<String> {
        let mut st = self.lock();
        self.firmware_locked(&mut st)
    }

    fn firmware_locked(&self, st: &mut Inner) -> Result<String> {
        if let Some(fw) = &st.firmware {
            return Ok(fw.clone());
        }
        let fw = self.backend.read_firmware_version()?;
        st.firmware = Some(fw.clone());
        Ok(fw)
    }

    /// Fails with [`EcError::FirmwareMismatch`] unless the EC firmware matches
    /// the board profile. Returns the firmware string on success.
    pub fn check_firmware(&self) -> Result<String> {
        let fw = self.firmware_version()?;
        self.board.ensure_firmware(&fw)?;
        Ok(fw)
    }

    // -- primitive verified access ---------------------------------------------

    pub fn read_byte(&self, reg: u8) -> Result<u8> {
        let _g = self.lock();
        self.backend.read_byte(reg)
    }

    fn pace(&self, st: &mut Inner) {
        if let Some(last) = st.last_write {
            let elapsed = last.elapsed();
            if elapsed < self.config.min_write_spacing {
                thread::sleep(self.config.min_write_spacing - elapsed);
            }
        }
    }

    /// Remembers the full Cooler Boost byte whenever `reg` is that register.
    fn note_cooler_boost_raw(&self, st: &mut Inner, reg: u8, raw: u8) {
        if reg == self.board.cooler_boost_reg {
            st.last_cooler_boost_raw = Some(raw);
        }
    }

    fn raw_write(&self, st: &mut Inner, reg: u8, val: u8) -> Result<()> {
        self.pace(st);
        let r = self.backend.write_byte(reg, val);
        st.last_write = Some(Instant::now());
        r
    }

    /// Writes `val` and confirms by read-back; caller holds the lock.
    fn write_confirm_locked(
        &self,
        st: &mut Inner,
        reg: u8,
        before: u8,
        val: u8,
    ) -> Result<RegisterVerification> {
        let mut actual = before;
        self.note_cooler_boost_raw(st, reg, before);
        for attempt in 0..=MAX_WRITE_RETRIES {
            self.raw_write(st, reg, val)?;
            if !self.config.settle_delay.is_zero() {
                thread::sleep(self.config.settle_delay);
            }
            actual = self.backend.read_byte(reg)?;
            self.note_cooler_boost_raw(st, reg, actual);
            if actual == val {
                debug!(reg, before, val, retries = attempt, "EC write verified");
                return Ok(RegisterVerification {
                    reg,
                    before,
                    expected: val,
                    actual,
                    retries: attempt,
                });
            }
            warn!(
                reg,
                expected = val,
                actual,
                attempt,
                "EC write read-back mismatch"
            );
        }
        Err(EcError::VerificationMismatch {
            reg,
            expected: val,
            actual,
            retries: MAX_WRITE_RETRIES,
        })
    }

    fn write_verified_locked(
        &self,
        st: &mut Inner,
        reg: u8,
        val: u8,
    ) -> Result<RegisterVerification> {
        let before = self.backend.read_byte(reg)?;
        self.write_confirm_locked(st, reg, before, val)
    }

    /// Like [`write_verified_locked`](Self::write_verified_locked), but a
    /// register that already holds `val` is reported verified without the
    /// write, settle delay or read-back.
    fn write_verified_if_changed_locked(
        &self,
        st: &mut Inner,
        reg: u8,
        val: u8,
    ) -> Result<RegisterVerification> {
        let before = self.backend.read_byte(reg)?;
        self.note_cooler_boost_raw(st, reg, before);
        if before == val {
            return Ok(RegisterVerification {
                reg,
                before,
                expected: val,
                actual: before,
                retries: 0,
            });
        }
        self.write_confirm_locked(st, reg, before, val)
    }

    fn rmw_verified_locked(
        &self,
        st: &mut Inner,
        reg: u8,
        mask: u8,
        value_bits: u8,
    ) -> Result<RegisterVerification> {
        let before = self.backend.read_byte(reg)?;
        self.note_cooler_boost_raw(st, reg, before);
        let encoded = (before & !mask) | (value_bits & mask);
        self.write_confirm_locked(st, reg, before, encoded)
    }

    /// `read before -> write -> settle -> read back`, with
    /// [`MAX_WRITE_RETRIES`] automatic re-write on mismatch.
    pub fn write_verified(&self, reg: u8, val: u8) -> Result<RegisterVerification> {
        let mut st = self.lock();
        self.write_verified_locked(&mut st, reg, val)
    }

    /// [`write_verified`](Self::write_verified) that skips the write (and its
    /// settle + read-back) when the register already holds `val`.
    pub fn write_verified_if_changed(&self, reg: u8, val: u8) -> Result<RegisterVerification> {
        let mut st = self.lock();
        self.write_verified_if_changed_locked(&mut st, reg, val)
    }

    /// Read-modify-write of the bits in `mask` (other bits preserved),
    /// verified against the full re-encoded byte.
    pub fn rmw_verified(&self, reg: u8, mask: u8, value_bits: u8) -> Result<RegisterVerification> {
        let mut st = self.lock();
        self.rmw_verified_locked(&mut st, reg, mask, value_bits)
    }

    // -- telemetry -----------------------------------------------------------

    /// Converts raw tachometer period to RPM: `multiplier / raw`, 0 if `raw == 0`.
    /// Convenience for [`RpmFormula::PeriodDivisor`]; telemetry uses the
    /// board's configured [`RpmFormula`].
    pub fn rpm_from_raw(multiplier: u32, raw: u16) -> u16 {
        RpmFormula::PeriodDivisor.compute(multiplier, raw)
    }

    pub fn read_shift_mode(&self) -> Result<ShiftMode> {
        let _g = self.lock();
        self.read_shift_mode_unlocked()
    }

    fn read_shift_mode_unlocked(&self) -> Result<ShiftMode> {
        let reg = self.board.shift_mode_reg;
        let raw = self.backend.read_byte(reg)?;
        self.board
            .shift_modes
            .decode(raw)
            .ok_or(EcError::UnknownRegisterValue {
                reg,
                value: raw,
                what: "shift mode",
            })
    }

    pub fn read_fan_mode(&self) -> Result<FanMode> {
        let _g = self.lock();
        self.read_fan_mode_unlocked()
    }

    fn read_fan_mode_unlocked(&self) -> Result<FanMode> {
        let reg = self.board.fan_mode_reg;
        let raw = self.backend.read_byte(reg)?;
        self.board
            .fan_modes
            .decode(raw)
            .ok_or(EcError::UnknownRegisterValue {
                reg,
                value: raw,
                what: "fan mode",
            })
    }

    pub fn read_cooler_boost(&self) -> Result<bool> {
        let mut st = self.lock();
        let reg = self.board.cooler_boost_reg;
        let raw = self.backend.read_byte(reg)?;
        self.note_cooler_boost_raw(&mut st, reg, raw);
        Ok(raw & self.board.cooler_boost_mask != 0)
    }

    /// Reads all EC-side telemetry; OS-side values are passed in by the caller.
    pub fn read_telemetry_ec(
        &self,
        ac_online: bool,
        battery_pct: u8,
        charge_rate_mw: i32,
        cpu_util_pct: f32,
    ) -> Result<TelemetrySnapshot> {
        self.read_telemetry_ec_opts(ac_online, battery_pct, charge_rate_mw, cpu_util_pct, true)
    }

    /// [`read_telemetry_ec`](Self::read_telemetry_ec) with optional
    /// preference reads: when `read_prefs` is `false` the charge-limit,
    /// keyboard-backlight and Fn-swap registers are skipped and reported as
    /// `None` (callers overlay their own cached values).
    pub fn read_telemetry_ec_opts(
        &self,
        ac_online: bool,
        battery_pct: u8,
        charge_rate_mw: i32,
        cpu_util_pct: f32,
        read_prefs: bool,
    ) -> Result<TelemetrySnapshot> {
        let mut st = self.lock();
        let b = &self.board;
        let firmware = self.firmware_locked(&mut st)?;
        let cpu_temp_c = self.backend.read_byte(b.cpu_temp_reg)?;
        let fan_pct = self.backend.read_byte(b.cpu_fan_pct_reg)?;
        let hi = self.backend.read_byte(b.fan_rpm_high_reg)?;
        let lo = self.backend.read_byte(b.fan_rpm_low_reg)?;
        let fan_rpm = b
            .rpm_formula
            .compute(b.rpm_multiplier, u16::from_be_bytes([hi, lo]));
        let shift_mode = self.read_shift_mode_unlocked()?;
        let fan_mode = self.read_fan_mode_unlocked()?;
        let cooler_boost_raw = self.backend.read_byte(b.cooler_boost_reg)?;
        self.note_cooler_boost_raw(&mut st, b.cooler_boost_reg, cooler_boost_raw);
        let cooler_boost = cooler_boost_raw & b.cooler_boost_mask != 0;
        // Optional features: backend errors propagate, undecodable values
        // read as `None` so one odd preference byte never blanks telemetry.
        let charge_limit_pct = match &b.charge_limit {
            Some(c) if read_prefs => c.decode(self.backend.read_byte(c.reg)?),
            _ => None,
        };
        let keyboard_backlight = match &b.keyboard_backlight {
            Some(k) if read_prefs => k.decode(self.backend.read_byte(k.reg)?),
            _ => None,
        };
        let fn_swapped = match &b.fn_swap {
            Some(f) if read_prefs => f.decode(self.backend.read_byte(f.reg)?),
            _ => None,
        };
        let (gpu_temp_c, gpu_fan_pct, gpu_fan_rpm) = match &b.gpu_fan {
            Some(g) => {
                let t = self.read_gpu_fan_unlocked(g)?;
                (t.temp_c, Some(t.fan_pct), Some(t.fan_rpm))
            }
            None => (None, None, None),
        };
        Ok(TelemetrySnapshot {
            firmware,
            cpu_temp_c,
            fan_pct,
            fan_rpm,
            shift_mode,
            fan_mode,
            cooler_boost,
            ac_online,
            battery_pct,
            charge_rate_mw,
            cpu_util_pct,
            charge_limit_pct,
            keyboard_backlight,
            fn_swapped,
            gpu_temp_c,
            gpu_fan_pct,
            gpu_fan_rpm,
            battery_design_capacity_mwh: None,
            battery_full_capacity_mwh: None,
            battery_health_pct: None,
            battery_cycle_count: None,
            os_epp_percent: None,
            os_boost_mode: None,
            os_autonomous_mode: None,
            os_max_cpu_pct: None,
            os_power_overlay: None,
            cpu_freq_mhz: None,
            cpu_perf_pct: None,
            cpu_throttled: false,
        })
    }

    // -- hardware preferences ------------------------------------------------

    /// Battery charge limit in percent; `Ok(None)` if the board lacks the
    /// feature, `Err(UnknownRegisterValue)` if the byte is not `offset + 0..=100`.
    pub fn read_charge_limit(&self) -> Result<Option<u8>> {
        let Some(c) = self.board.charge_limit else {
            return Ok(None);
        };
        let raw = self.read_byte(c.reg)?;
        c.decode(raw)
            .map(Some)
            .ok_or(EcError::UnknownRegisterValue {
                reg: c.reg,
                value: raw,
                what: "charge limit",
            })
    }

    /// Writes `offset + pct` and verifies it. `pct` must be in
    /// `min_pct..=max_pct`; nothing is written otherwise.
    pub fn set_charge_limit(&self, pct: u8) -> Result<RegisterVerification> {
        let c = self
            .board
            .charge_limit
            .ok_or(EcError::Unsupported("charge limit"))?;
        if !c.contains(pct) {
            return Err(EcError::InvalidArgument(format!(
                "charge limit {pct}% outside {}..={}%",
                c.min_pct, c.max_pct
            )));
        }
        self.write_verified(c.reg, c.encode(pct))
    }

    /// Keyboard backlight level; `Ok(None)` if the board lacks the feature.
    pub fn read_keyboard_backlight(&self) -> Result<Option<u8>> {
        let Some(k) = self.board.keyboard_backlight else {
            return Ok(None);
        };
        let raw = self.read_byte(k.reg)?;
        k.decode(raw)
            .map(Some)
            .ok_or(EcError::UnknownRegisterValue {
                reg: k.reg,
                value: raw,
                what: "keyboard backlight",
            })
    }

    /// Writes `base + level` (`level` in `0..=max_level`) and verifies it.
    pub fn set_keyboard_backlight(&self, level: u8) -> Result<RegisterVerification> {
        let k = self
            .board
            .keyboard_backlight
            .ok_or(EcError::Unsupported("keyboard backlight"))?;
        if level > k.max_level {
            return Err(EcError::InvalidArgument(format!(
                "keyboard backlight level {level} outside 0..={}",
                k.max_level
            )));
        }
        self.write_verified(k.reg, k.encode(level))
    }

    /// Whether Win/Fn are swapped; `Ok(None)` if the board lacks the feature.
    pub fn read_fn_swap(&self) -> Result<Option<bool>> {
        let Some(f) = self.board.fn_swap else {
            return Ok(None);
        };
        let raw = self.read_byte(f.reg)?;
        f.decode(raw)
            .map(Some)
            .ok_or(EcError::UnknownRegisterValue {
                reg: f.reg,
                value: raw,
                what: "fn swap",
            })
    }

    /// Strict RMW of the swap bits; every unmasked bit is preserved and the
    /// whole re-encoded byte must read back.
    pub fn set_fn_swap(&self, swapped: bool) -> Result<RegisterVerification> {
        let f = self.board.fn_swap.ok_or(EcError::Unsupported("fn swap"))?;
        self.rmw_verified(f.reg, f.mask, f.bits(swapped))
    }

    // -- high-level setters --------------------------------------------------

    pub fn set_shift_mode(&self, mode: ShiftMode) -> Result<RegisterVerification> {
        self.write_verified(
            self.board.shift_mode_reg,
            self.board.shift_modes.encode(mode),
        )
    }

    pub fn set_fan_mode(&self, mode: FanMode) -> Result<RegisterVerification> {
        self.write_verified(self.board.fan_mode_reg, self.board.fan_modes.encode(mode))
    }

    pub fn set_cooler_boost(&self, enabled: bool) -> Result<RegisterVerification> {
        let mask = self.board.cooler_boost_mask;
        self.rmw_verified(
            self.board.cooler_boost_reg,
            mask,
            if enabled { mask } else { 0 },
        )
    }

    /// Emergency Cooler Boost ON for when telemetry is failing.
    ///
    /// If the Cooler Boost byte has been seen before, writes
    /// `last | cooler_boost_mask` with zero reads, no read-back, and an
    /// uncancelled backend write (stays queued behind a stuck call even if
    /// this caller times out). On a cold start (never seen) it falls back to
    /// the verified RMW so unknown bits are never clobbered.
    pub fn force_cooler_boost_on_best_effort(&self) -> Result<()> {
        let mut st = self.lock();
        let Some(raw) = st.last_cooler_boost_raw else {
            drop(st);
            return self.set_cooler_boost(true).map(|_| ());
        };
        let reg = self.board.cooler_boost_reg;
        let val = raw | self.board.cooler_boost_mask;
        self.pace(&mut st);
        let r = self.backend.write_byte_uncancelled(reg, val);
        st.last_write = Some(Instant::now());
        r?;
        st.last_cooler_boost_raw = Some(val);
        Ok(())
    }

    /// Validates `curve`, switches the fan to [`FanMode::Advanced`] if needed,
    /// then writes and verifies all 19 curve registers. Registers that already
    /// hold their target value are verified without being rewritten.
    ///
    /// The whole sequence holds the controller lock. On error the EC may be
    /// left partially updated; the error identifies the failing register.
    pub fn apply_fan_curve(&self, curve: &FanCurve) -> Result<VerificationReceipt> {
        curve.validate_for_board(&self.board)?;
        let pairs = curve.encode_for_board(&self.board);
        let mut st = self.lock();
        let mut ops = Vec::with_capacity(pairs.len() + 1);

        let mode_reg = self.board.fan_mode_reg;
        let advanced = self.board.fan_modes.encode(FanMode::Advanced);
        let current_mode = self.backend.read_byte(mode_reg)?;
        if current_mode != advanced {
            ops.push(self.write_confirm_locked(&mut st, mode_reg, current_mode, advanced)?);
        }
        for (reg, val) in pairs {
            ops.push(self.write_verified_if_changed_locked(&mut st, reg, val)?);
        }
        Ok(VerificationReceipt::from_operations(ops))
    }

    // -- second (GPU) fan --------------------------------------------------------

    /// Live GPU-fan sensors; [`EcError::Unsupported`] on single-fan boards.
    pub fn read_gpu_fan_telemetry(&self) -> Result<GpuFanTelemetry> {
        let g = self
            .board
            .gpu_fan
            .ok_or(EcError::Unsupported("second (GPU) fan"))?;
        let _g = self.lock();
        self.read_gpu_fan_unlocked(&g)
    }

    /// Reads the GPU bank's sensors; caller holds the lock.
    fn read_gpu_fan_unlocked(&self, g: &SecondaryFanConfig) -> Result<GpuFanTelemetry> {
        let temp_c = decode_gpu_temp(self.backend.read_byte(g.temp_reg)?);
        let fan_pct = self.backend.read_byte(g.fan_pct_reg)?;
        let hi = self.backend.read_byte(g.rpm_high_reg)?;
        let lo = self.backend.read_byte(g.rpm_low_reg)?;
        Ok(GpuFanTelemetry {
            temp_c,
            fan_pct,
            fan_rpm: g
                .rpm_formula
                .compute(g.rpm_multiplier, u16::from_be_bytes([hi, lo])),
        })
    }

    /// Validates `curve` against the GPU fan's speed limits, switches the fan
    /// to [`FanMode::Advanced`] if needed (the mode register is shared), then
    /// writes and verifies all 19 GPU curve registers.
    /// [`EcError::Unsupported`] on single-fan boards and on shared-curve
    /// boards without GPU curve registers; nothing is written.
    pub fn apply_gpu_fan_curve(&self, curve: &FanCurve) -> Result<VerificationReceipt> {
        let g = self
            .board
            .gpu_fan
            .ok_or(EcError::Unsupported("second (GPU) fan"))?;
        if !g.has_curve_regs() {
            return Err(EcError::Unsupported("GPU fan curve (shared curve board)"));
        }
        curve.validate(g.min_speed, g.max_speed)?;
        let pairs = curve
            .encode_for_gpu_fan(&self.board)
            .ok_or(EcError::Unsupported("second (GPU) fan"))?;
        let mut st = self.lock();
        let mut ops = Vec::with_capacity(pairs.len() + 1);
        let mode_reg = self.board.fan_mode_reg;
        let advanced = self.board.fan_modes.encode(FanMode::Advanced);
        let current_mode = self.backend.read_byte(mode_reg)?;
        if current_mode != advanced {
            ops.push(self.write_confirm_locked(&mut st, mode_reg, current_mode, advanced)?);
        }
        for (reg, val) in pairs {
            ops.push(self.write_verified_if_changed_locked(&mut st, reg, val)?);
        }
        Ok(VerificationReceipt::from_operations(ops))
    }

    pub fn read_fan_curve(&self) -> Result<FanCurve> {
        let _g = self.lock();
        FanCurve::decode_from_regs(&self.board, |reg| self.backend.read_byte(reg))
    }

    /// Re-reads the EC and compares it against `expected` without writing.
    /// Mismatches are reported in the receipt (`verified == false`), not as
    /// errors; only backend failures return `Err`.
    pub fn verify_expected_state(&self, expected: &ExpectedState) -> Result<VerificationReceipt> {
        let _g = self.lock();
        let b = &self.board;
        let mut ops = Vec::new();
        let mut check = |reg: u8, want: u8| -> Result<()> {
            let actual = self.backend.read_byte(reg)?;
            ops.push(RegisterVerification {
                reg,
                before: actual,
                expected: want,
                actual,
                retries: 0,
            });
            Ok(())
        };
        if let Some(m) = expected.shift_mode {
            check(b.shift_mode_reg, b.shift_modes.encode(m))?;
        }
        if let Some(m) = expected.fan_mode {
            check(b.fan_mode_reg, b.fan_modes.encode(m))?;
        }
        if let Some(curve) = &expected.fan_curve {
            for (reg, val) in curve.encode_for_board(b) {
                check(reg, val)?;
            }
        }
        // `None` on single-fan and shared-curve boards: nothing to audit.
        if let Some(pairs) = expected
            .gpu_fan_curve
            .as_ref()
            .and_then(|curve| curve.encode_for_gpu_fan(b))
        {
            for (reg, val) in pairs {
                check(reg, val)?;
            }
        }
        if let (Some(pct), Some(c)) = (expected.charge_limit_pct, &b.charge_limit) {
            check(c.reg, c.encode(pct))?;
        }
        if let (Some(level), Some(k)) = (expected.keyboard_backlight, &b.keyboard_backlight) {
            check(k.reg, k.encode(level))?;
        }
        // Bitfields compare only their masked bits; record the expected full byte.
        let mut check_bits = |reg: u8, encode: &dyn Fn(u8) -> u8| -> Result<()> {
            let actual = self.backend.read_byte(reg)?;
            ops.push(RegisterVerification {
                reg,
                before: actual,
                expected: encode(actual),
                actual,
                retries: 0,
            });
            Ok(())
        };
        if let Some(on) = expected.cooler_boost {
            let mask = b.cooler_boost_mask;
            check_bits(b.cooler_boost_reg, &|a| {
                (a & !mask) | if on { mask } else { 0 }
            })?;
        }
        if let (Some(swapped), Some(f)) = (expected.fn_swapped, &b.fn_swap) {
            check_bits(f.reg, &|a| f.encode(a, swapped))?;
        }
        let receipt = VerificationReceipt::from_operations(ops);
        Ok(if receipt.verified {
            receipt
        } else {
            let n = receipt.operations.iter().filter(|o| !o.is_ok()).count();
            receipt.with_note(format!("{n} register(s) differ from expected state"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::MockEcBackend;
    use std::sync::Arc;

    fn ctl() -> EcController<MockEcBackend> {
        let board = BoardProfile::ms_14c4();
        let mock = MockEcBackend::default();
        mock.poke(board.shift_mode_reg, board.shift_modes.balanced);
        mock.poke(board.fan_mode_reg, board.fan_modes.auto);
        mock.poke(board.cooler_boost_reg, 0x02);
        EcController::with_config(mock, board, ControllerConfig::IMMEDIATE)
    }

    fn curve() -> FanCurve {
        FanCurve {
            up_thresholds: [50, 58, 65, 72, 80, 88],
            down_deltas: [4, 4, 4, 5, 5, 6],
            speeds: [0, 35, 50, 65, 80, 100, 150],
        }
    }

    #[test]
    fn write_verified_happy_path() {
        let c = ctl();
        c.backend().poke(0x40, 0x11);
        let v = c.write_verified(0x40, 0x22).unwrap();
        assert_eq!(
            v,
            RegisterVerification {
                reg: 0x40,
                before: 0x11,
                expected: 0x22,
                actual: 0x22,
                retries: 0
            }
        );
        assert_eq!(c.backend().write_log(), vec![(0x40, 0x22)]);
    }

    #[test]
    fn write_verified_retries_once_on_dropped_write() {
        let c = ctl();
        c.backend().drop_next_writes(0x40, 1);
        let v = c.write_verified(0x40, 0x22).unwrap();
        assert_eq!(v.retries, 1);
        assert_eq!(c.backend().write_log().len(), 2);
    }

    #[test]
    fn write_verified_retries_once_on_corrupted_readback() {
        let c = ctl();
        // First read is "before" (corrupted harmlessly), second is the first verify.
        c.backend().corrupt_next_reads(0x40, 2, 0x01);
        let v = c.write_verified(0x40, 0x22).unwrap();
        assert_eq!(v.retries, 1);
        assert_eq!(v.actual, 0x22);
    }

    #[test]
    fn write_verified_fails_after_retry_exhausted() {
        let c = ctl();
        c.backend().set_sticky_bits(0x40, 0x01, 0x01);
        let err = c.write_verified(0x40, 0x22).unwrap_err();
        match err {
            EcError::VerificationMismatch {
                reg,
                expected,
                actual,
                retries,
            } => {
                assert_eq!((reg, expected, actual, retries), (0x40, 0x22, 0x23, 1));
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(c.backend().write_log().len(), 2);
    }

    #[test]
    fn write_verified_propagates_backend_errors() {
        let c = ctl();
        c.backend().fail_next_writes(1);
        assert!(matches!(
            c.write_verified(0x40, 1),
            Err(EcError::Backend(_))
        ));
        c.backend().fail_next_reads(1);
        assert!(matches!(
            c.write_verified(0x40, 1),
            Err(EcError::Backend(_))
        ));
    }

    #[test]
    fn rmw_preserves_unmasked_bits() {
        let c = ctl();
        let reg = c.board().cooler_boost_reg;
        c.backend().poke(reg, 0b0101_0011);
        let v = c.rmw_verified(reg, 0x80, 0xFF).unwrap();
        assert_eq!(v.before, 0b0101_0011);
        assert_eq!(v.expected, 0b1101_0011);
        assert_eq!(c.backend().peek(reg), 0b1101_0011);
        let v = c.rmw_verified(reg, 0x80, 0x00).unwrap();
        assert_eq!(v.expected, 0b0101_0011);
    }

    #[test]
    fn rmw_verifies_against_encoded_byte() {
        let c = ctl();
        let reg = c.board().cooler_boost_reg;
        c.backend().poke(reg, 0x02);
        // Firmware holds bit 0 high; it is already high before the RMW, so
        // before = 0x03, encoded = 0x83, and the read-back matches.
        c.backend().set_sticky_bits(reg, 0x01, 0x01);
        c.rmw_verified(reg, 0x80, 0x80).unwrap();
        // Bit 1 reads high before the write but firmware clears it on every
        // write: encoded 0x82 reads back as 0x80 -> mismatch on the full byte
        // even though the masked cooler-boost bit itself was set.
        c.backend().set_sticky_bits(reg, 0x02, 0x00);
        c.backend().poke(reg, 0x02);
        assert!(matches!(
            c.rmw_verified(reg, 0x80, 0x80),
            Err(EcError::VerificationMismatch {
                expected: 0x82,
                actual: 0x80,
                ..
            })
        ));
    }

    #[test]
    fn set_modes_and_cooler_boost() {
        let c = ctl();
        let b = c.board().clone();
        for m in ShiftMode::ALL {
            let v = c.set_shift_mode(m).unwrap();
            assert_eq!(v.reg, b.shift_mode_reg);
            assert_eq!(c.read_shift_mode().unwrap(), m);
        }
        for m in FanMode::ALL {
            c.set_fan_mode(m).unwrap();
            assert_eq!(c.read_fan_mode().unwrap(), m);
        }
        c.set_cooler_boost(true).unwrap();
        assert!(c.read_cooler_boost().unwrap());
        assert_eq!(c.backend().peek(b.cooler_boost_reg), 0x82);
        c.set_cooler_boost(false).unwrap();
        assert!(!c.read_cooler_boost().unwrap());
        assert_eq!(c.backend().peek(b.cooler_boost_reg), 0x02);
    }

    #[test]
    fn force_cooler_boost_on_writes_without_reads_once_seen() {
        let c = ctl();
        let b = c.board().clone();
        c.backend().poke(b.cooler_boost_reg, 0b0101_0011);
        assert!(!c.read_cooler_boost().unwrap());
        c.backend().clear_write_log();
        let reads_before = c.backend().read_count();

        c.force_cooler_boost_on_best_effort().unwrap();

        assert_eq!(c.backend().read_count(), reads_before, "no reads");
        let expected = 0b0101_0011 | b.cooler_boost_mask;
        assert_eq!(
            c.backend().write_log(),
            vec![(b.cooler_boost_reg, expected)],
            "exactly one write, unmasked bits preserved"
        );
        assert_eq!(c.backend().peek(b.cooler_boost_reg), expected);
    }

    #[test]
    fn force_cooler_boost_on_cold_start_uses_verified_rmw() {
        let c = ctl();
        let b = c.board().clone();
        c.backend().poke(b.cooler_boost_reg, 0b0101_0011);
        c.force_cooler_boost_on_best_effort().unwrap();
        assert!(c.backend().read_count() >= 2, "read before + read-back");
        assert_eq!(
            c.backend().peek(b.cooler_boost_reg),
            0b0101_0011 | b.cooler_boost_mask
        );
    }

    #[test]
    fn telemetry_decodes_registers() {
        let c = ctl();
        let b = c.board().clone();
        let m = c.backend();
        m.poke(b.cpu_temp_reg, 63);
        m.poke(b.cpu_fan_pct_reg, 44);
        // raw = 0x0096 = 150 -> 478000 / 150 = 3186
        m.poke(b.fan_rpm_high_reg, 0x00);
        m.poke(b.fan_rpm_low_reg, 0x96);
        m.poke(b.shift_mode_reg, b.shift_modes.silent);
        m.poke(b.fan_mode_reg, b.fan_modes.advanced);
        m.poke(b.cooler_boost_reg, 0x80);
        // Live MS-14C4 values: 60 % limit, backlight off, keys not swapped.
        m.poke(0xD7, 0xBC);
        m.poke(0xD3, 0x80);
        m.poke(0xE8, 0x00);
        let t = c.read_telemetry_ec(true, 77, -9000, 12.5).unwrap();
        assert_eq!(
            t,
            TelemetrySnapshot {
                firmware: "14C4EMS1.116".into(),
                cpu_temp_c: 63,
                fan_pct: 44,
                fan_rpm: 3186,
                shift_mode: ShiftMode::Silent,
                fan_mode: FanMode::Advanced,
                cooler_boost: true,
                ac_online: true,
                battery_pct: 77,
                charge_rate_mw: -9000,
                cpu_util_pct: 12.5,
                charge_limit_pct: Some(60),
                keyboard_backlight: Some(0),
                fn_swapped: Some(false),
                gpu_temp_c: None,
                gpu_fan_pct: None,
                gpu_fan_rpm: None,
                battery_design_capacity_mwh: None,
                battery_full_capacity_mwh: None,
                battery_health_pct: None,
                battery_cycle_count: None,
                os_epp_percent: None,
                os_boost_mode: None,
                os_autonomous_mode: None,
                os_max_cpu_pct: None,
                os_power_overlay: None,
                cpu_freq_mhz: None,
                cpu_perf_pct: None,
                cpu_throttled: false,
            }
        );
        // Undecodable preference bytes read as None without failing telemetry.
        m.poke(0xD7, 0x05);
        m.poke(0xD3, 0x99);
        m.poke(0xE8, 0x10 | 0x01);
        let t = c.read_telemetry_ec(true, 77, -9000, 12.5).unwrap();
        assert_eq!(t.charge_limit_pct, None);
        assert_eq!(t.keyboard_backlight, None);
        assert_eq!(t.fn_swapped, Some(true));
        // Telemetry never writes.
        assert!(m.write_log().is_empty());
    }

    fn bare_board_ctl() -> EcController<MockEcBackend> {
        let mut board = BoardProfile::ms_14c4();
        board.charge_limit = None;
        board.keyboard_backlight = None;
        board.fn_swap = None;
        let mock = MockEcBackend::default();
        mock.poke(board.shift_mode_reg, board.shift_modes.balanced);
        mock.poke(board.fan_mode_reg, board.fan_modes.auto);
        EcController::with_config(mock, board, ControllerConfig::IMMEDIATE)
    }

    #[test]
    fn charge_limit_read_write_and_validation() {
        let c = ctl();
        c.backend().poke(0xD7, 0xBC);
        assert_eq!(c.read_charge_limit().unwrap(), Some(60));
        let v = c.set_charge_limit(80).unwrap();
        assert_eq!(
            v,
            RegisterVerification {
                reg: 0xD7,
                before: 0xBC,
                expected: 0x80 + 80,
                actual: 0x80 + 80,
                retries: 0
            }
        );
        assert_eq!(c.read_charge_limit().unwrap(), Some(80));
        c.set_charge_limit(100).unwrap();
        c.set_charge_limit(50).unwrap();
        let writes = c.backend().write_log().len();
        for bad in [0, 49, 101, 255] {
            assert!(
                matches!(c.set_charge_limit(bad), Err(EcError::InvalidArgument(_))),
                "{bad}"
            );
        }
        assert_eq!(
            c.backend().write_log().len(),
            writes,
            "rejected values never write"
        );
        // Dropped write surfaces as a verification mismatch.
        c.backend().set_sticky_bits(0xD7, 0xFF, 0xBC);
        assert!(matches!(
            c.set_charge_limit(70),
            Err(EcError::VerificationMismatch { reg: 0xD7, .. })
        ));
        c.backend().clear_sticky_bits(0xD7);
        c.backend().poke(0xD7, 0x00);
        assert!(matches!(
            c.read_charge_limit(),
            Err(EcError::UnknownRegisterValue { reg: 0xD7, .. })
        ));
    }

    #[test]
    fn keyboard_backlight_read_write_and_validation() {
        let c = ctl();
        c.backend().poke(0xD3, 0x80);
        assert_eq!(c.read_keyboard_backlight().unwrap(), Some(0));
        for level in 0..=3 {
            let v = c.set_keyboard_backlight(level).unwrap();
            assert_eq!(
                (v.reg, v.expected, v.actual),
                (0xD3, 0x80 + level, 0x80 + level)
            );
            assert_eq!(c.read_keyboard_backlight().unwrap(), Some(level));
        }
        assert!(matches!(
            c.set_keyboard_backlight(4),
            Err(EcError::InvalidArgument(_))
        ));
        assert_eq!(c.backend().peek(0xD3), 0x83);
    }

    #[test]
    fn fn_swap_is_strict_rmw() {
        let c = ctl();
        c.backend().poke(0xE8, 0b1010_0101);
        assert_eq!(c.read_fn_swap().unwrap(), Some(false));
        let v = c.set_fn_swap(true).unwrap();
        assert_eq!(
            (v.reg, v.before, v.expected),
            (0xE8, 0b1010_0101, 0b1011_0101)
        );
        assert_eq!(c.backend().peek(0xE8), 0b1011_0101);
        assert_eq!(c.read_fn_swap().unwrap(), Some(true));
        c.set_fn_swap(false).unwrap();
        assert_eq!(
            c.backend().peek(0xE8),
            0b1010_0101,
            "unmasked bits preserved"
        );
        // Firmware clearing an unmasked bit on write fails full-byte verification.
        c.backend().set_sticky_bits(0xE8, 0x01, 0x00);
        c.backend().poke(0xE8, 0b1010_0101);
        assert!(matches!(
            c.set_fn_swap(true),
            Err(EcError::VerificationMismatch {
                reg: 0xE8,
                expected: 0b1011_0101,
                ..
            })
        ));
    }

    #[test]
    fn optional_features_unsupported_without_profile_sections() {
        let c = bare_board_ctl();
        assert_eq!(c.read_charge_limit().unwrap(), None);
        assert_eq!(c.read_keyboard_backlight().unwrap(), None);
        assert_eq!(c.read_fn_swap().unwrap(), None);
        assert!(matches!(
            c.set_charge_limit(60),
            Err(EcError::Unsupported(_))
        ));
        assert!(matches!(
            c.set_keyboard_backlight(1),
            Err(EcError::Unsupported(_))
        ));
        assert!(matches!(c.set_fn_swap(true), Err(EcError::Unsupported(_))));
        assert!(c.backend().write_log().is_empty());
        let t = c.read_telemetry_ec(true, 50, 0, 0.0).unwrap();
        assert_eq!(
            (t.charge_limit_pct, t.keyboard_backlight, t.fn_swapped),
            (None, None, None)
        );
        // Tracked preferences are skipped on boards without them.
        let exp = ExpectedState {
            charge_limit_pct: Some(60),
            keyboard_backlight: Some(1),
            fn_swapped: Some(true),
            ..Default::default()
        };
        let r = c.verify_expected_state(&exp).unwrap();
        assert!(r.verified && r.operations.is_empty());
    }

    #[test]
    fn rpm_conversion() {
        type C = EcController<MockEcBackend>;
        assert_eq!(C::rpm_from_raw(478_000, 0), 0);
        assert_eq!(C::rpm_from_raw(478_000, 150), 3186);
        assert_eq!(C::rpm_from_raw(478_000, 1), u16::MAX);
        assert_eq!(C::rpm_from_raw(478_000, 0xFFFF), 7);

        let c = ctl();
        let b = c.board().clone();
        c.backend().poke(b.fan_rpm_high_reg, 0);
        c.backend().poke(b.fan_rpm_low_reg, 0);
        assert_eq!(c.read_telemetry_ec(false, 0, 0, 0.0).unwrap().fan_rpm, 0);
    }

    #[test]
    fn telemetry_reports_unknown_modes() {
        let c = ctl();
        c.backend().poke(c.board().shift_mode_reg, 0x00);
        assert!(matches!(
            c.read_telemetry_ec(true, 0, 0, 0.0),
            Err(EcError::UnknownRegisterValue { reg: 0xD2, .. })
        ));
    }

    #[test]
    fn firmware_is_cached_and_checked() {
        let c = ctl();
        assert_eq!(c.check_firmware().unwrap(), "14C4EMS1.116");
        c.backend().set_firmware("OTHER");
        assert_eq!(c.firmware_version().unwrap(), "14C4EMS1.116");

        let bad = EcController::with_config(
            MockEcBackend::new("16V5EMS1.107"),
            BoardProfile::ms_14c4(),
            ControllerConfig::IMMEDIATE,
        );
        assert!(matches!(
            bad.check_firmware(),
            Err(EcError::FirmwareMismatch { .. })
        ));
    }

    #[test]
    fn apply_and_read_fan_curve() {
        let c = ctl();
        let b = c.board().clone();
        let receipt = c.apply_fan_curve(&curve()).unwrap();
        assert!(receipt.verified);
        // fan mode switch + 19 curve regs
        assert_eq!(receipt.operations.len(), 20);
        assert_eq!(receipt.operations[0].reg, b.fan_mode_reg);
        assert_eq!(receipt.operations[0].expected, b.fan_modes.advanced);
        assert_eq!(c.read_fan_mode().unwrap(), FanMode::Advanced);
        assert_eq!(c.read_fan_curve().unwrap(), curve());

        // Already advanced: no mode write.
        let receipt = c.apply_fan_curve(&curve()).unwrap();
        assert_eq!(receipt.operations.len(), 19);
    }

    #[test]
    fn reapplying_identical_fan_curve_writes_nothing() {
        let c = ctl();
        c.apply_fan_curve(&curve()).unwrap();
        c.backend().clear_write_log();
        let receipt = c.apply_fan_curve(&curve()).unwrap();
        assert!(receipt.verified);
        assert_eq!(receipt.operations.len(), 19);
        assert!(receipt
            .operations
            .iter()
            .all(|o| o.retries == 0 && o.before == o.expected && o.actual == o.expected));
        assert!(c.backend().write_log().is_empty());

        // Only the register that differs is rewritten.
        let reg = c.board().curve_regs().next().unwrap();
        let want = c.backend().peek(reg);
        c.backend().poke(reg, want.wrapping_add(1));
        c.apply_fan_curve(&curve()).unwrap();
        assert_eq!(c.backend().write_log(), vec![(reg, want)]);
    }

    #[test]
    fn write_verified_if_changed_skips_identical_value() {
        let c = ctl();
        c.backend().poke(0x40, 0x22);
        let v = c.write_verified_if_changed(0x40, 0x22).unwrap();
        assert_eq!(
            v,
            RegisterVerification {
                reg: 0x40,
                before: 0x22,
                expected: 0x22,
                actual: 0x22,
                retries: 0
            }
        );
        assert!(c.backend().write_log().is_empty());
        c.write_verified_if_changed(0x40, 0x23).unwrap();
        assert_eq!(c.backend().write_log(), vec![(0x40, 0x23)]);
    }

    #[test]
    fn telemetry_without_prefs_skips_preference_registers() {
        let c = ctl();
        let m = c.backend();
        m.poke(0xD7, 0xBC);
        m.poke(0xD3, 0x80);
        m.poke(0xE8, 0x00);
        // Prime the firmware cache so both reads cost the same baseline.
        c.read_telemetry_ec(true, 50, 0, 0.0).unwrap();
        let r0 = m.read_count();
        let full = c.read_telemetry_ec_opts(true, 50, 0, 0.0, true).unwrap();
        let r1 = m.read_count();
        let lean = c.read_telemetry_ec_opts(true, 50, 0, 0.0, false).unwrap();
        let r2 = m.read_count();
        assert_eq!(
            (
                full.charge_limit_pct,
                full.keyboard_backlight,
                full.fn_swapped
            ),
            (Some(60), Some(0), Some(false))
        );
        assert_eq!(
            (
                lean.charge_limit_pct,
                lean.keyboard_backlight,
                lean.fn_swapped
            ),
            (None, None, None)
        );
        assert_eq!((r1 - r0) - (r2 - r1), 3, "three preference reads skipped");
        assert_eq!(lean.cpu_temp_c, full.cpu_temp_c);
        assert_eq!(lean.shift_mode, full.shift_mode);
        assert!(m.write_log().is_empty());
    }

    #[test]
    fn apply_fan_curve_rejects_invalid_without_writing() {
        let c = ctl();
        let mut bad = curve();
        bad.speeds[6] = 200;
        assert!(matches!(
            c.apply_fan_curve(&bad),
            Err(EcError::InvalidCurve(_))
        ));
        assert!(c.backend().write_log().is_empty());
    }

    #[test]
    fn apply_fan_curve_surfaces_mismatch() {
        let c = ctl();
        c.backend().set_sticky_bits(0x75, 0x80, 0x80);
        assert!(matches!(
            c.apply_fan_curve(&curve()),
            Err(EcError::VerificationMismatch { reg: 0x75, .. })
        ));
    }

    #[test]
    fn verify_expected_state_reports_mismatches() {
        let c = ctl();
        c.set_shift_mode(ShiftMode::Silent).unwrap();
        c.apply_fan_curve(&curve()).unwrap();
        c.set_cooler_boost(true).unwrap();
        let writes_before = c.backend().write_log().len();

        let mut exp = ExpectedState {
            shift_mode: Some(ShiftMode::Silent),
            fan_mode: Some(FanMode::Advanced),
            cooler_boost: Some(true),
            fan_curve: Some(curve()),
            ..Default::default()
        };
        let r = c.verify_expected_state(&exp).unwrap();
        assert!(r.verified, "{r:?}");
        assert_eq!(r.operations.len(), 1 + 1 + 19 + 1);
        assert!(r.note.is_none());

        exp.shift_mode = Some(ShiftMode::HighPerformance);
        exp.cooler_boost = Some(false);
        let r = c.verify_expected_state(&exp).unwrap();
        assert!(!r.verified);
        assert_eq!(r.operations.iter().filter(|o| !o.is_ok()).count(), 2);
        assert!(r.note.unwrap().contains('2'));
        exp.shift_mode = Some(ShiftMode::Silent);
        exp.cooler_boost = Some(true);

        // Hardware preferences are audited once tracked.
        let writes_before = writes_before + 3;
        c.set_charge_limit(60).unwrap();
        c.set_keyboard_backlight(2).unwrap();
        c.backend().poke(0xE8, 0x41);
        c.set_fn_swap(true).unwrap();
        exp.charge_limit_pct = Some(60);
        exp.keyboard_backlight = Some(2);
        exp.fn_swapped = Some(true);
        let r = c.verify_expected_state(&exp).unwrap();
        assert!(r.verified, "{r:?}");
        assert_eq!(r.operations.len(), 1 + 1 + 19 + 1 + 3);
        let fn_op = r.operations.iter().find(|o| o.reg == 0xE8).unwrap();
        assert_eq!(fn_op.expected, 0x51, "full byte with unmasked bits");
        c.backend().poke(0xD7, 0x80 + 100);
        c.backend().poke(0xD3, 0x80);
        c.backend().poke(0xE8, 0x41);
        let r = c.verify_expected_state(&exp).unwrap();
        assert_eq!(r.operations.iter().filter(|o| !o.is_ok()).count(), 3);

        assert!(
            c.verify_expected_state(&ExpectedState::default())
                .unwrap()
                .verified
        );
        assert_eq!(
            c.backend().write_log().len(),
            writes_before,
            "verify must not write"
        );
    }

    #[test]
    fn write_spacing_is_enforced() {
        let board = BoardProfile::ms_14c4();
        let c = EcController::with_config(
            MockEcBackend::default(),
            board,
            ControllerConfig {
                min_write_spacing: Duration::from_millis(20),
                settle_delay: Duration::ZERO,
            },
        );
        let start = Instant::now();
        for i in 0..4 {
            c.write_verified(0x40, i).unwrap();
        }
        // 3 gaps of >= 20ms between 4 writes.
        assert!(start.elapsed() >= Duration::from_millis(60));
    }

    #[test]
    fn concurrent_rmw_is_serialized() {
        let mock = Arc::new(MockEcBackend::default());
        let c = Arc::new(EcController::with_config(
            Arc::clone(&mock),
            BoardProfile::ms_14c4(),
            ControllerConfig::IMMEDIATE,
        ));
        let handles: Vec<_> = (0..8u8)
            .map(|bit| {
                let c = Arc::clone(&c);
                thread::spawn(move || {
                    for _ in 0..50 {
                        c.rmw_verified(0x50, 1 << bit, 0xFF).unwrap();
                        c.rmw_verified(0x50, 1 << bit, 0x00).unwrap();
                    }
                    c.rmw_verified(0x50, 1 << bit, 0xFF).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(mock.peek(0x50), 0xFF);
    }

    #[test]
    fn gpu_fan_unsupported_on_single_fan_board() {
        let c = ctl();
        assert!(matches!(
            c.read_gpu_fan_telemetry(),
            Err(EcError::Unsupported(_))
        ));
        assert!(matches!(
            c.apply_gpu_fan_curve(&curve()),
            Err(EcError::Unsupported(_))
        ));
        assert!(c.backend().write_log().is_empty());
    }

    #[test]
    fn gpu_fan_telemetry_and_curve_on_dual_fan_board() {
        let mut board = BoardProfile::from_toml_str(&crate::board::tests::dual_fan_toml()).unwrap();
        board.down_threshold_mode = crate::board::DownThresholdMode::Absolute;
        let g = board.gpu_fan.unwrap();
        let mock = MockEcBackend::default();
        mock.poke(board.fan_mode_reg, board.fan_modes.auto);
        mock.poke(g.temp_reg, 71);
        mock.poke(g.fan_pct_reg, 55);
        mock.poke(g.rpm_high_reg, 0x00);
        mock.poke(g.rpm_low_reg, 0x96);
        let c = EcController::with_config(mock, board.clone(), ControllerConfig::IMMEDIATE);
        assert_eq!(
            c.read_gpu_fan_telemetry().unwrap(),
            GpuFanTelemetry {
                temp_c: Some(71),
                fan_pct: 55,
                fan_rpm: 3186
            }
        );
        let r = c.apply_gpu_fan_curve(&curve()).unwrap();
        assert!(r.verified);
        assert_eq!(r.operations.len(), 20, "mode switch + 19 GPU regs");
        assert_eq!(c.read_fan_mode().unwrap(), FanMode::Advanced);
        // Absolute mode: down register holds up - delta.
        assert_eq!(c.backend().peek(g.down_threshold_regs.unwrap()[0]), 50 - 4);
        assert_eq!(c.backend().peek(g.curve_speed_regs.unwrap()[6]), 150);
        // The CPU curve block was not touched.
        assert!(c
            .backend()
            .write_log()
            .iter()
            .all(|(r, _)| !board.curve_regs().any(|x| x == *r)));
        let mut bad = curve();
        bad.speeds[6] = 151;
        assert!(matches!(
            c.apply_gpu_fan_curve(&bad),
            Err(EcError::InvalidCurve(_))
        ));
    }

    /// Dual-fan controller from `toml`, CPU modes primed, GPU sensors poked.
    fn gpu_ctl(toml: &str, temp: u8, pct: u8, rpm: [u8; 2]) -> EcController<MockEcBackend> {
        let board = BoardProfile::from_toml_str(toml).unwrap();
        let g = board.gpu_fan.unwrap();
        let mock = MockEcBackend::default();
        mock.poke(board.shift_mode_reg, board.shift_modes.balanced);
        mock.poke(board.fan_mode_reg, board.fan_modes.auto);
        mock.poke(g.temp_reg, temp);
        mock.poke(g.fan_pct_reg, pct);
        mock.poke(g.rpm_high_reg, rpm[0]);
        mock.poke(g.rpm_low_reg, rpm[1]);
        EcController::with_config(mock, board, ControllerConfig::IMMEDIATE)
    }

    #[test]
    fn decode_gpu_temp_handles_sleeping_dgpu() {
        assert_eq!(decode_gpu_temp(0x00), None);
        assert_eq!(decode_gpu_temp(0xFF), None);
        assert_eq!(decode_gpu_temp(62), Some(62));
        assert_eq!(decode_gpu_temp(1), Some(1));
        assert_eq!(decode_gpu_temp(0xFE), Some(0xFE));
    }

    #[test]
    fn sleeping_dgpu_reads_as_none() {
        let dual = crate::board::tests::dual_fan_toml();
        for raw in [0x00, 0xFF] {
            let c = gpu_ctl(&dual, raw, 0, [0, 0]);
            assert_eq!(
                c.read_gpu_fan_telemetry().unwrap().temp_c,
                None,
                "{raw:#04X}"
            );
            let t = c.read_telemetry_ec(true, 50, 0, 0.0).unwrap();
            assert_eq!(t.gpu_temp_c, None, "{raw:#04X}");
            // The fan bank itself still reports (idle) values.
            assert_eq!((t.gpu_fan_pct, t.gpu_fan_rpm), (Some(0), Some(0)));
            assert!(c.backend().write_log().is_empty());
        }
    }

    #[test]
    fn active_dgpu_reports_telemetry() {
        // raw period 0x0096 = 150 -> 478000 / 150 = 3186 rpm.
        let c = gpu_ctl(&crate::board::tests::dual_fan_toml(), 62, 48, [0x00, 0x96]);
        assert_eq!(
            c.read_gpu_fan_telemetry().unwrap(),
            GpuFanTelemetry {
                temp_c: Some(62),
                fan_pct: 48,
                fan_rpm: 3186
            }
        );
        let t = c.read_telemetry_ec(true, 50, 0, 0.0).unwrap();
        assert_eq!(
            (t.gpu_temp_c, t.gpu_fan_pct, t.gpu_fan_rpm),
            (Some(62), Some(48), Some(3186))
        );
    }

    #[test]
    fn single_fan_board_has_no_gpu_telemetry() {
        let t = ctl().read_telemetry_ec(true, 50, 0, 0.0).unwrap();
        assert_eq!(
            (t.gpu_temp_c, t.gpu_fan_pct, t.gpu_fan_rpm),
            (None, None, None)
        );
    }

    #[test]
    fn linear_factor_rpm_in_telemetry() {
        // Shared-curve board: GPU RPM = raw * 100 (0x0022 = 34 -> 3400).
        let c = gpu_ctl(
            &crate::board::tests::shared_curve_toml(),
            55,
            40,
            [0x00, 0x22],
        );
        assert_eq!(c.read_gpu_fan_telemetry().unwrap().fan_rpm, 3400);
        assert_eq!(
            c.read_telemetry_ec(true, 50, 0, 0.0).unwrap().gpu_fan_rpm,
            Some(3400)
        );

        // CPU fan honours the board-level formula too.
        let mut board = BoardProfile::ms_14c4();
        board.rpm_formula = RpmFormula::LinearFactor;
        board.rpm_multiplier = 50;
        let mock = MockEcBackend::default();
        mock.poke(board.shift_mode_reg, board.shift_modes.balanced);
        mock.poke(board.fan_mode_reg, board.fan_modes.auto);
        mock.poke(board.fan_rpm_high_reg, 0x00);
        mock.poke(board.fan_rpm_low_reg, 60);
        let c = EcController::with_config(mock, board, ControllerConfig::IMMEDIATE);
        assert_eq!(c.read_telemetry_ec(true, 50, 0, 0.0).unwrap().fan_rpm, 3000);
    }

    #[test]
    fn shared_curve_board_refuses_gpu_fan_curve() {
        let c = gpu_ctl(&crate::board::tests::shared_curve_toml(), 55, 40, [0, 0]);
        assert!(matches!(
            c.apply_gpu_fan_curve(&curve()),
            Err(EcError::Unsupported("GPU fan curve (shared curve board)"))
        ));
        assert!(c.backend().write_log().is_empty(), "nothing written");
        // The CPU curve still applies normally.
        assert!(c.apply_fan_curve(&curve()).unwrap().verified);
        // A tracked GPU curve is skipped (no registers to audit).
        let r = c
            .verify_expected_state(&ExpectedState {
                gpu_fan_curve: Some(curve()),
                ..Default::default()
            })
            .unwrap();
        assert!(r.verified && r.operations.is_empty());
    }

    #[test]
    fn verify_expected_state_checks_gpu_fan_curve() {
        let c = gpu_ctl(&crate::board::tests::dual_fan_toml(), 60, 40, [0, 0]);
        let g = c.board().gpu_fan.unwrap();
        c.apply_gpu_fan_curve(&curve()).unwrap();
        let writes = c.backend().write_log().len();

        let exp = ExpectedState {
            gpu_fan_curve: Some(curve()),
            ..Default::default()
        };
        let r = c.verify_expected_state(&exp).unwrap();
        assert!(r.verified, "{r:?}");
        assert_eq!(r.operations.len(), 19);
        assert!(r
            .operations
            .iter()
            .all(|o| g.curve_regs().any(|reg| reg == o.reg)));

        // Firmware reverting one GPU speed register is reported.
        let speed6 = g.curve_speed_regs.unwrap()[6];
        c.backend().poke(speed6, 80);
        let r = c.verify_expected_state(&exp).unwrap();
        assert!(!r.verified);
        let bad: Vec<_> = r.operations.iter().filter(|o| !o.is_ok()).collect();
        assert_eq!(bad.len(), 1);
        assert_eq!(
            (bad[0].reg, bad[0].expected, bad[0].actual),
            (speed6, 150, 80)
        );

        // Untracked: the GPU block is not audited.
        let r = c.verify_expected_state(&ExpectedState::default()).unwrap();
        assert!(r.operations.is_empty());
        assert_eq!(
            c.backend().write_log().len(),
            writes,
            "verify must not write"
        );

        // Single-fan board: tracked GPU curve is skipped.
        let r = ctl().verify_expected_state(&exp).unwrap();
        assert!(r.verified && r.operations.is_empty());
    }

    #[test]
    fn controller_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EcController<MockEcBackend>>();
        assert_send_sync::<EcController<Box<dyn EcBackend>>>();
    }
}
