//! `msi-oxide-ec` daemon: runs as a Windows Service (LocalSystem, Session 0)
//! or interactively with `--console`.
//!
//! * [`pipe`] – zero-admin Win32 Named Pipe server (overlapped I/O, explicit DACL).
//! * [`telemetry`] – Session-0 sensors: `GetSystemTimes`, `GetSystemPowerStatus`,
//!   WMI `BatteryStatus`.
//! * [`presence`] – Modern Standby aware presence state machine.
//! * [`runtime`] – [`DaemonRuntime`]: config, startup safety, policy tick loop,
//!   IPC request handling, clean shutdown.
//! * [`service`] – SCM integration, power/session notifications, install/uninstall.
//! * [`wmi_events`] – best-effort `MSI_Event` (hardware hotkey) subscription.
//! * [`smbios`] – board identity from `Win32_BaseBoard` / `Win32_ComputerSystem`.
//! * [`state_store`] – crash-safe `state.json` (active one-shot top-up).
//! * [`logging`] – tracing setup.
//!
//! The pipe server, runtime and service are Windows-only; [`presence`],
//! [`state_store`] and the pure parts of [`telemetry`] build everywhere.

pub mod logging;
pub mod presence;
pub mod state_store;
pub mod telemetry;

#[cfg(windows)]
pub mod os_power;
#[cfg(windows)]
pub mod pipe;
#[cfg(windows)]
pub mod runtime;
#[cfg(windows)]
pub mod service;
#[cfg(windows)]
pub mod smbios;
#[cfg(windows)]
pub mod wmi_events;

pub use presence::PresenceTracker;
#[cfg(windows)]
pub use runtime::{DaemonError, DaemonRuntime, PresenceEvent, RuntimeOptions};
pub use telemetry::{
    aggregate_battery_health, read_battery_health, BatteryHealth, CpuLoadSampler, FixedSensors,
    NativeSensors, OsSample, OsSensors, PowerSampler,
};
