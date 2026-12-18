//! Core library for `msi-oxide-ec`: board profiles, fan-curve model, and
//! verified, serialized EC register access.
//!
//! Layering:
//!
//! * [`board`] – data-only register maps loaded from `boards/*.toml`.
//! * [`curve`] – the 7-point fan curve and its register encoding.
//! * [`backend`] – the byte-level [`EcBackend`] trait plus [`MockEcBackend`].
//! * `wmi_backend` (Windows only) – [`MsiAcpiBackend`] over `root\WMI` → `MSI_ACPI`.
//! * [`controller`] – [`EcController`]: pacing, read-back verification, retries.
//! * [`config`] – [`DaemonConfig`]: TOML-serializable Auto-Mode tuning.
//! * [`auto_mode`] – [`AutoModeEngine`]: pure, deterministic policy state machine.
//! * [`probe`] – read-only hardware probe for onboarding new boards.
//! * [`tune`] – pure acoustic calibration math behind `msi-ec tune`.

pub mod acpi_abi;
pub mod auto_mode;
pub mod backend;
pub mod board;
pub mod config;
pub mod controller;
pub mod curve;
pub mod error;
pub mod probe;
pub mod tune;
#[cfg(windows)]
pub mod wmi_backend;

pub use auto_mode::{AutoModeEngine, PolicyDecision, SystemSignals};
pub use backend::{EcBackend, MockEcBackend};
pub use board::{
    BitfieldFeatureConfig, BoardMatch, BoardProfile, BoardRegistry, ChargeLimitConfig,
    DownThresholdMode, FanModeValues, FnSwapConfig, KeyboardBacklightConfig, RpmFormula,
    SecondaryFanConfig, ShiftModeValues,
};
pub use config::{blend_curves, DaemonConfig, TopUpSchedule, Weekday};
pub use controller::{
    decode_gpu_temp, ControllerConfig, EcController, ExpectedState, GpuFanTelemetry,
};
pub use curve::FanCurve;
pub use error::{EcError, Result};
pub use probe::{
    detect_optional_candidates, dump_ec_ram, looks_like_charge_limit, run_probe_readonly,
    run_probe_with_write_check, run_probe_with_write_check_timed, run_rpm_formula_pulse,
    test_optional_feature, EcDump, EcReadError, FanBankProbe, OptionalCandidates, ProbeEvent,
    ProbeReport, RpmPulseResult, SmbiosInfo, WriteCheck, ALT_CHARGE_LIMIT_REG, RPM_PULSE_DURATION,
};
pub use tune::{build_sweep_curve, compute_calibration, CalibrationResult, RpmSample};
#[cfg(windows)]
pub use wmi_backend::MsiAcpiBackend;

/// Re-export of the IPC protocol types used in this crate's public API.
pub use msi_ec_protocol as protocol;
