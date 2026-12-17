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

pub mod acpi_abi;
pub mod auto_mode;
pub mod backend;
pub mod board;
pub mod config;
pub mod controller;
pub mod curve;
pub mod error;
#[cfg(windows)]
pub mod wmi_backend;

pub use auto_mode::{AutoModeEngine, PolicyDecision, SystemSignals};
pub use backend::{EcBackend, MockEcBackend};
pub use board::{
    BoardProfile, ChargeLimitConfig, DownThresholdMode, FanModeValues, FnSwapConfig,
    KeyboardBacklightConfig, ShiftModeValues,
};
pub use config::{blend_curves, DaemonConfig};
pub use controller::{ControllerConfig, EcController, ExpectedState};
pub use curve::FanCurve;
pub use error::{EcError, Result};
#[cfg(windows)]
pub use wmi_backend::MsiAcpiBackend;

/// Re-export of the IPC protocol types used in this crate's public API.
pub use msi_ec_protocol as protocol;
