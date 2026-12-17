//! 7-point fan curve model.
//!
//! The EC uses six temperature thresholds splitting the range into seven
//! speed bands. Crossing `up_thresholds[i]` upward moves to band `i + 1`;
//! dropping to `up_thresholds[i] - down_deltas[i]` moves back to band `i`.

use serde::{Deserialize, Serialize};

use crate::board::{BoardProfile, DownThresholdMode};
use crate::error::{EcError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FanCurve {
    /// Temperatures (°C) at which the fan steps up to the next band.
    pub up_thresholds: [u8; 6],
    /// Hysteresis (°C) below each up threshold before stepping back down.
    pub down_deltas: [u8; 6],
    /// Fan speed for each of the seven bands (board units, `min..=max_speed`).
    pub speeds: [u8; 7],
}

impl FanCurve {
    /// Checks the curve is safe to write:
    /// * `up_thresholds` strictly increasing,
    /// * every `down_deltas[i]` in `1..=up_thresholds[i]`,
    /// * every speed in `min_speed..=max_speed`.
    pub fn validate(&self, min_speed: u8, max_speed: u8) -> Result<()> {
        let bad = |m: String| Err(EcError::InvalidCurve(m));
        for (i, w) in self.up_thresholds.windows(2).enumerate() {
            if w[1] <= w[0] {
                return bad(format!(
                    "up_thresholds must be strictly increasing: [{}]={} then [{}]={}",
                    i,
                    w[0],
                    i + 1,
                    w[1]
                ));
            }
        }
        for (i, (&d, &up)) in self.down_deltas.iter().zip(&self.up_thresholds).enumerate() {
            if d < 1 {
                return bad(format!("down_deltas[{i}] must be >= 1"));
            }
            if d > up {
                return bad(format!(
                    "down_deltas[{i}]={d} exceeds up_thresholds[{i}]={up}"
                ));
            }
        }
        for (i, &s) in self.speeds.iter().enumerate() {
            if !(min_speed..=max_speed).contains(&s) {
                return bad(format!("speeds[{i}]={s} outside {min_speed}..={max_speed}"));
            }
        }
        Ok(())
    }

    /// Validates against a board's speed limits.
    pub fn validate_for_board(&self, board: &BoardProfile) -> Result<()> {
        self.validate(board.min_speed, board.max_speed)
    }

    /// Raises every hysteresis delta to at least `min_delta`, capped at the
    /// matching up threshold so the curve stays valid. Prevents fan "hunting"
    /// when a threshold sits right at a steady-state temperature.
    pub fn enforce_min_low_hysteresis(&mut self, min_delta: u8) {
        for (d, &up) in self.down_deltas.iter_mut().zip(&self.up_thresholds) {
            if *d < min_delta {
                *d = min_delta.min(up);
            }
        }
    }

    /// Encodes the curve as `(register, value)` pairs for `board`, in the
    /// canonical order: six up thresholds, six down thresholds, seven speeds.
    ///
    /// In [`DownThresholdMode::Absolute`] the down register receives
    /// `up - delta` (saturating at 0).
    pub fn encode_for_board(&self, board: &BoardProfile) -> Vec<(u8, u8)> {
        self.encode_with(
            &board.up_threshold_regs,
            &board.down_threshold_regs,
            &board.curve_speed_regs,
            board.down_threshold_mode,
        )
    }

    /// Like [`Self::encode_for_board`] but for the board's second (GPU) fan
    /// bank. `None` on single-fan boards and on shared-curve boards whose
    /// GPU bank has no curve registers of its own.
    pub fn encode_for_gpu_fan(&self, board: &BoardProfile) -> Option<Vec<(u8, u8)>> {
        let g = board.gpu_fan.as_ref()?;
        match (
            &g.up_threshold_regs,
            &g.down_threshold_regs,
            &g.curve_speed_regs,
        ) {
            (Some(up), Some(down), Some(speeds)) => {
                Some(self.encode_with(up, down, speeds, board.down_threshold_mode))
            }
            _ => None,
        }
    }

    /// Encodes against an explicit register bank.
    pub fn encode_with(
        &self,
        up_regs: &[u8; 6],
        down_regs: &[u8; 6],
        speed_regs: &[u8; 7],
        mode: DownThresholdMode,
    ) -> Vec<(u8, u8)> {
        let mut out = Vec::with_capacity(19);
        out.extend(up_regs.iter().copied().zip(self.up_thresholds));
        out.extend(
            down_regs
                .iter()
                .zip(self.down_deltas.iter().zip(&self.up_thresholds))
                .map(|(&reg, (&d, &up))| {
                    let v = match mode {
                        DownThresholdMode::Offset => d,
                        DownThresholdMode::Absolute => up.saturating_sub(d),
                    };
                    (reg, v)
                }),
        );
        out.extend(speed_regs.iter().copied().zip(self.speeds));
        out
    }

    /// Reconstructs a curve by reading each of the board's curve registers
    /// through `read`. Does not validate (hardware state is reported as-is);
    /// in absolute mode an absolute value above its up threshold decodes to
    /// a delta of 0.
    pub fn decode_from_regs<F>(board: &BoardProfile, mut read: F) -> Result<Self>
    where
        F: FnMut(u8) -> Result<u8>,
    {
        let mut c = FanCurve {
            up_thresholds: [0; 6],
            down_deltas: [0; 6],
            speeds: [0; 7],
        };
        for (dst, &reg) in c.up_thresholds.iter_mut().zip(&board.up_threshold_regs) {
            *dst = read(reg)?;
        }
        for (i, &reg) in board.down_threshold_regs.iter().enumerate() {
            let raw = read(reg)?;
            c.down_deltas[i] = match board.down_threshold_mode {
                DownThresholdMode::Offset => raw,
                DownThresholdMode::Absolute => c.up_thresholds[i].saturating_sub(raw),
            };
        }
        for (dst, &reg) in c.speeds.iter_mut().zip(&board.curve_speed_regs) {
            *dst = read(reg)?;
        }
        Ok(c)
    }

    /// Convenience: decode from a slice of `(register, value)` pairs (e.g. the
    /// output of [`Self::encode_for_board`]). Missing registers are an error.
    pub fn decode_from_pairs(board: &BoardProfile, pairs: &[(u8, u8)]) -> Result<Self> {
        Self::decode_from_regs(board, |reg| {
            pairs
                .iter()
                .find(|(r, _)| *r == reg)
                .map(|(_, v)| *v)
                .ok_or_else(|| EcError::InvalidCurve(format!("missing register 0x{reg:02X}")))
        })
    }
}

impl From<FanCurve> for msi_ec_protocol::FanCurveSpec {
    fn from(c: FanCurve) -> Self {
        Self {
            up_thresholds: c.up_thresholds,
            down_deltas: c.down_deltas,
            speeds: c.speeds,
        }
    }
}

/// Structural conversion only: call [`FanCurve::validate_for_board`] before
/// writing a curve that arrived over IPC.
impl From<msi_ec_protocol::FanCurveSpec> for FanCurve {
    fn from(s: msi_ec_protocol::FanCurveSpec) -> Self {
        Self {
            up_thresholds: s.up_thresholds,
            down_deltas: s.down_deltas,
            speeds: s.speeds,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_spec_roundtrip() {
        let c = sample();
        let spec: msi_ec_protocol::FanCurveSpec = c.into();
        assert_eq!(spec.speeds, c.speeds);
        assert_eq!(FanCurve::from(spec), c);
    }

    fn sample() -> FanCurve {
        FanCurve {
            up_thresholds: [55, 62, 68, 74, 80, 88],
            down_deltas: [3, 3, 4, 4, 5, 5],
            speeds: [0, 40, 55, 70, 85, 100, 150],
        }
    }

    #[test]
    fn valid_curve_passes() {
        sample().validate(0, 150).unwrap();
        sample()
            .validate_for_board(&BoardProfile::ms_14c4())
            .unwrap();
    }

    #[test]
    fn rejects_non_monotonic_thresholds() {
        let mut c = sample();
        c.up_thresholds[3] = c.up_thresholds[2];
        assert!(matches!(c.validate(0, 150), Err(EcError::InvalidCurve(_))));
        c.up_thresholds[3] = c.up_thresholds[2] - 1;
        assert!(c.validate(0, 150).is_err());
    }

    #[test]
    fn rejects_bad_deltas() {
        let mut c = sample();
        c.down_deltas[0] = 0;
        assert!(c.validate(0, 150).is_err());
        let mut c = sample();
        c.down_deltas[0] = c.up_thresholds[0] + 1;
        assert!(c.validate(0, 150).is_err());
        let mut c = sample();
        c.down_deltas[0] = c.up_thresholds[0];
        c.validate(0, 150).unwrap();
    }

    #[test]
    fn rejects_out_of_range_speeds() {
        let mut c = sample();
        c.speeds[6] = 151;
        assert!(c.validate(0, 150).is_err());
        let mut c = sample();
        c.speeds[0] = 0;
        assert!(c.validate(10, 150).is_err());
    }

    #[test]
    fn min_hysteresis_is_enforced_and_capped() {
        let mut c = sample();
        c.up_thresholds[0] = 2;
        c.up_thresholds[1] = 60;
        c.down_deltas = [1, 1, 8, 1, 2, 9];
        c.enforce_min_low_hysteresis(4);
        assert_eq!(c.down_deltas, [2, 4, 8, 4, 4, 9]);
        c.validate(0, 150).unwrap();
    }

    #[test]
    fn offset_encode_decode_roundtrip() {
        let b = BoardProfile::ms_14c4();
        let c = sample();
        let regs = c.encode_for_board(&b);
        assert_eq!(regs.len(), 19);
        assert_eq!(regs[0], (0x6A, 55));
        assert_eq!(regs[6], (0x7A, 3));
        assert_eq!(regs[12], (0x72, 0));
        assert_eq!(regs[18], (0x78, 150));
        assert_eq!(
            regs.iter().map(|(r, _)| *r).collect::<Vec<_>>(),
            b.curve_regs().collect::<Vec<_>>()
        );
        assert_eq!(FanCurve::decode_from_pairs(&b, &regs).unwrap(), c);
    }

    #[test]
    fn absolute_encode_decode_roundtrip() {
        let mut b = BoardProfile::ms_14c4();
        b.down_threshold_mode = DownThresholdMode::Absolute;
        let c = sample();
        let regs = c.encode_for_board(&b);
        assert_eq!(regs[6], (0x7A, 52));
        assert_eq!(regs[11], (0x7F, 83));
        assert_eq!(FanCurve::decode_from_pairs(&b, &regs).unwrap(), c);
    }

    #[test]
    fn decode_propagates_read_errors() {
        let b = BoardProfile::ms_14c4();
        assert!(FanCurve::decode_from_pairs(&b, &[]).is_err());
        let r = FanCurve::decode_from_regs(&b, |_| Err(EcError::Backend("boom".into())));
        assert!(matches!(r, Err(EcError::Backend(_))));
    }
}
