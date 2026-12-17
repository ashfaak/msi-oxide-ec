//! Verified, serialized, rate-limited EC access on top of an [`EcBackend`].

use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use msi_ec_protocol::{
    FanMode, RegisterVerification, ShiftMode, TelemetrySnapshot, VerificationReceipt,
};
use tracing::{debug, warn};

use crate::backend::EcBackend;
use crate::board::BoardProfile;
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

/// Fan state the caller expects the EC to be in; `None` fields are skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpectedState {
    pub shift_mode: Option<ShiftMode>,
    pub fan_mode: Option<FanMode>,
    pub cooler_boost: Option<bool>,
    pub fan_curve: Option<FanCurve>,
}

#[derive(Debug, Default)]
struct Inner {
    last_write: Option<Instant>,
    firmware: Option<String>,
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
        for attempt in 0..=MAX_WRITE_RETRIES {
            self.raw_write(st, reg, val)?;
            if !self.config.settle_delay.is_zero() {
                thread::sleep(self.config.settle_delay);
            }
            actual = self.backend.read_byte(reg)?;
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

    fn write_verified_locked(&self, st: &mut Inner, reg: u8, val: u8) -> Result<RegisterVerification> {
        let before = self.backend.read_byte(reg)?;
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
        let encoded = (before & !mask) | (value_bits & mask);
        self.write_confirm_locked(st, reg, before, encoded)
    }

    /// `read before -> write -> settle -> read back`, with
    /// [`MAX_WRITE_RETRIES`] automatic re-write on mismatch.
    pub fn write_verified(&self, reg: u8, val: u8) -> Result<RegisterVerification> {
        let mut st = self.lock();
        self.write_verified_locked(&mut st, reg, val)
    }

    /// Read-modify-write of the bits in `mask` (other bits preserved),
    /// verified against the full re-encoded byte.
    pub fn rmw_verified(&self, reg: u8, mask: u8, value_bits: u8) -> Result<RegisterVerification> {
        let mut st = self.lock();
        self.rmw_verified_locked(&mut st, reg, mask, value_bits)
    }

    // -- telemetry -----------------------------------------------------------

    /// Converts raw tachometer period to RPM: `multiplier / raw`, 0 if `raw == 0`.
    pub fn rpm_from_raw(multiplier: u32, raw: u16) -> u16 {
        if raw == 0 {
            0
        } else {
            (multiplier / u32::from(raw)).min(u32::from(u16::MAX)) as u16
        }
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
        let _g = self.lock();
        Ok(self.backend.read_byte(self.board.cooler_boost_reg)? & self.board.cooler_boost_mask != 0)
    }

    /// Reads all EC-side telemetry; OS-side values are passed in by the caller.
    pub fn read_telemetry_ec(
        &self,
        ac_online: bool,
        battery_pct: u8,
        charge_rate_mw: i32,
        cpu_util_pct: f32,
    ) -> Result<TelemetrySnapshot> {
        let mut st = self.lock();
        let b = &self.board;
        let firmware = self.firmware_locked(&mut st)?;
        let cpu_temp_c = self.backend.read_byte(b.cpu_temp_reg)?;
        let fan_pct = self.backend.read_byte(b.cpu_fan_pct_reg)?;
        let hi = self.backend.read_byte(b.fan_rpm_high_reg)?;
        let lo = self.backend.read_byte(b.fan_rpm_low_reg)?;
        let fan_rpm = Self::rpm_from_raw(b.rpm_multiplier, u16::from_be_bytes([hi, lo]));
        let shift_mode = self.read_shift_mode_unlocked()?;
        let fan_mode = self.read_fan_mode_unlocked()?;
        let cooler_boost = self.backend.read_byte(b.cooler_boost_reg)? & b.cooler_boost_mask != 0;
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
        })
    }

    // -- high-level setters --------------------------------------------------

    pub fn set_shift_mode(&self, mode: ShiftMode) -> Result<RegisterVerification> {
        self.write_verified(self.board.shift_mode_reg, self.board.shift_modes.encode(mode))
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

    /// Validates `curve`, switches the fan to [`FanMode::Advanced`] if needed,
    /// then writes and verifies all 19 curve registers.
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
            ops.push(self.write_verified_locked(&mut st, reg, val)?);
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
        // Cooler boost compares only its bit; record the expected full byte.
        if let Some(on) = expected.cooler_boost {
            let reg = b.cooler_boost_reg;
            let actual = self.backend.read_byte(reg)?;
            let want = (actual & !b.cooler_boost_mask) | if on { b.cooler_boost_mask } else { 0 };
            ops.push(RegisterVerification {
                reg,
                before: actual,
                expected: want,
                actual,
                retries: 0,
            });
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
        assert!(matches!(c.write_verified(0x40, 1), Err(EcError::Backend(_))));
        c.backend().fail_next_reads(1);
        assert!(matches!(c.write_verified(0x40, 1), Err(EcError::Backend(_))));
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
            }
        );
        // Telemetry never writes.
        assert!(m.write_log().is_empty());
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
    fn apply_fan_curve_rejects_invalid_without_writing() {
        let c = ctl();
        let mut bad = curve();
        bad.speeds[6] = 200;
        assert!(matches!(c.apply_fan_curve(&bad), Err(EcError::InvalidCurve(_))));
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

        assert!(c.verify_expected_state(&ExpectedState::default()).unwrap().verified);
        assert_eq!(c.backend().write_log().len(), writes_before, "verify must not write");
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
    fn controller_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EcController<MockEcBackend>>();
        assert_send_sync::<EcController<Box<dyn EcBackend>>>();
    }
}
