//! Windows Service integration: SCM dispatcher, control handler, power /
//! session notifications, and `install` / `uninstall`.
//!
//! # Event flow
//!
//! The SCM calls our control handler on its own thread. The handler only
//! translates controls into [`ServiceEvent`]s on an `mpsc` channel; the
//! service main thread owns the [`DaemonRuntime`] and consumes the channel.
//!
//! # Power setting notifications
//!
//! Registered with `RegisterPowerSettingNotification(status_handle, guid,
//! DEVICE_NOTIFY_SERVICE_HANDLE)` *after* the service reports `Running` with
//! `POWER_EVENT` accepted, because Windows sends each setting's current value
//! right after registration and the SCM drops events a service does not
//! accept yet.
//!
//! * `GUID_CONSOLE_DISPLAY_STATE`: display on / off / dimmed (S0ix entry/exit).
//! * `GUID_LIDSWITCH_STATE_CHANGE`: lid open / closed.
//! * `GUID_GLOBAL_USER_PRESENCE`: combined user presence across sessions;
//!   drives `UserPresent`.
//!
//! `GUID_SESSION_USER_PRESENCE` is deliberately **not** registered: Windows
//! delivers it only to interactive sessions (never to Session 0), so
//! registering it from a service only produced a startup warning.

use std::ffi::OsString;
use std::os::windows::io::AsRawHandle;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use msi_ec_core::MsiAcpiBackend;
use tracing::{debug, error, info, warn};
use windows::core::GUID;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{
    RegisterPowerSettingNotification, UnregisterPowerSettingNotification, HPOWERNOTIFY,
};
use windows::Win32::System::SystemServices::{
    GUID_CONSOLE_DISPLAY_STATE, GUID_GLOBAL_USER_PRESENCE, GUID_LIDSWITCH_STATE_CHANGE,
};
use windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_SERVICE_HANDLE;
use windows_service::service::{
    DisplayState, LidSwitchStateChange, PowerBroadcastSetting, PowerEventParam, ServiceAccess,
    ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceDependency,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType, SessionChangeReason,
    UserStatus,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::runtime::{DaemonRuntime, PresenceEvent, RuntimeOptions};
use crate::telemetry::NativeSensors;

/// SCM service name.
pub const SERVICE_NAME: &str = "msi-oxide-ec";
/// SCM display name.
pub const SERVICE_DISPLAY_NAME: &str = "MSI Oxide EC Daemon";
/// SCM description.
pub const SERVICE_DESCRIPTION: &str =
    "Driver-free fan, Shift and Cooler Boost control for MSI laptops (msi-oxide-ec).";

const SERVICE_TYPE: ServiceType = ServiceType::OWN_PROCESS;
/// Service-specific exit code reported when startup fails.
const EXIT_STARTUP_FAILED: u32 = 1;

/// Win32 `ERROR_SERVICE_EXISTS`: `CreateService` on an already-installed name.
pub const ERROR_SERVICE_EXISTS: i32 = 1073;
/// Win32 `ERROR_SERVICE_DOES_NOT_EXIST`: `OpenService` on an unknown name.
pub const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;

fn is_winapi_err(e: &windows_service::Error, code: i32) -> bool {
    matches!(e, windows_service::Error::Winapi(io) if io.raw_os_error() == Some(code))
}

/// True when `e` is the SCM reporting that the service is already installed.
pub fn is_service_exists_err(e: &windows_service::Error) -> bool {
    is_winapi_err(e, ERROR_SERVICE_EXISTS)
}

/// True when `e` is the SCM reporting that the service is not installed.
pub fn is_service_missing_err(e: &windows_service::Error) -> bool {
    is_winapi_err(e, ERROR_SERVICE_DOES_NOT_EXIST)
}

/// Messages from the SCM control handler to the service main thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceEvent {
    Stop,
    Presence(PresenceEvent),
}

/// Translates a power event into a presence event, if it is one we use.
pub fn map_power_event(p: PowerEventParam) -> Option<PresenceEvent> {
    match p {
        PowerEventParam::PowerStatusChange => Some(PresenceEvent::PowerStatusChanged),
        PowerEventParam::ResumeAutomatic | PowerEventParam::ResumeSuspend => {
            Some(PresenceEvent::ResumeAutomatic)
        }
        PowerEventParam::PowerSettingChange(s) => match s {
            PowerBroadcastSetting::ConsoleDisplayState(d) => {
                Some(PresenceEvent::DisplayOn(!matches!(d, DisplayState::Off)))
            }
            PowerBroadcastSetting::LidSwitchStateChange(l) => Some(PresenceEvent::LidOpen(
                matches!(l, LidSwitchStateChange::Open),
            )),
            PowerBroadcastSetting::GlobalUserPresence(u) => {
                Some(PresenceEvent::UserPresent(matches!(u, UserStatus::Present)))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Translates a control into a [`ServiceEvent`] and the handler's result.
pub fn map_control(control: ServiceControl) -> (Option<ServiceEvent>, ServiceControlHandlerResult) {
    use ServiceControlHandlerResult::{NoError, NotImplemented};
    match control {
        ServiceControl::Stop | ServiceControl::Shutdown => (Some(ServiceEvent::Stop), NoError),
        ServiceControl::Interrogate => (None, NoError),
        ServiceControl::PowerEvent(p) => (map_power_event(p).map(ServiceEvent::Presence), NoError),
        ServiceControl::SessionChange(s) => {
            let ev = match s.reason {
                SessionChangeReason::SessionLock => Some(PresenceEvent::SessionLocked(true)),
                SessionChangeReason::SessionUnlock => Some(PresenceEvent::SessionLocked(false)),
                _ => None,
            };
            (ev.map(ServiceEvent::Presence), NoError)
        }
        _ => (None, NotImplemented),
    }
}

// ---------------------------------------------------------------------------
// Power setting notification registrations (RAII)
// ---------------------------------------------------------------------------

/// Power settings registered from Session 0 (see the module docs for why
/// `GUID_SESSION_USER_PRESENCE` is absent).
pub const POWER_SETTINGS: [(&str, &GUID); 3] = [
    ("GUID_CONSOLE_DISPLAY_STATE", &GUID_CONSOLE_DISPLAY_STATE),
    ("GUID_LIDSWITCH_STATE_CHANGE", &GUID_LIDSWITCH_STATE_CHANGE),
    ("GUID_GLOBAL_USER_PRESENCE", &GUID_GLOBAL_USER_PRESENCE),
];

/// Services the daemon needs running first: `Winmgmt` hosts the
/// `root\WMI` → `MSI_ACPI` provider every EC access goes through.
pub fn service_dependencies() -> Vec<ServiceDependency> {
    vec![ServiceDependency::Service(OsString::from("Winmgmt"))]
}

/// Registered power-setting notifications; unregistered on drop.
pub struct PowerNotifications(Vec<(&'static str, HPOWERNOTIFY)>);

impl PowerNotifications {
    /// Registers every GUID we care about against the service status handle.
    /// Individual failures are logged and skipped.
    pub fn register(status: &ServiceStatusHandle) -> Self {
        let recipient = HANDLE(status.as_raw_handle());
        let mut regs = Vec::new();
        for (name, guid) in POWER_SETTINGS {
            // SAFETY: valid service status handle and GUID pointer.
            match unsafe {
                RegisterPowerSettingNotification(recipient, guid, DEVICE_NOTIFY_SERVICE_HANDLE)
            } {
                Ok(h) => {
                    debug!(setting = name, "registered power setting notification");
                    regs.push((name, h));
                }
                Err(e) => warn!(
                    setting = name,
                    "RegisterPowerSettingNotification failed: {e}"
                ),
            }
        }
        Self(regs)
    }
}

impl Drop for PowerNotifications {
    fn drop(&mut self) {
        for (name, h) in self.0.drain(..) {
            // SAFETY: handle came from RegisterPowerSettingNotification.
            if let Err(e) = unsafe { UnregisterPowerSettingNotification(h) } {
                warn!(
                    setting = name,
                    "UnregisterPowerSettingNotification failed: {e}"
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Service main
// ---------------------------------------------------------------------------

define_windows_service!(ffi_service_main, service_main);

/// Hands the process to the SCM dispatcher. Blocks until the service stops.
/// Fails with `ERROR_FAILED_SERVICE_CONTROLLER_CONNECT` when run from a console.
pub fn run_dispatcher() -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

fn service_main(_args: Vec<OsString>) {
    let _log_guard = crate::logging::init_service_logging();
    info!(
        version = msi_ec_protocol::PROTOCOL_VERSION,
        "service starting"
    );
    if let Err(e) = run_service() {
        error!("service failed: {e}");
    }
}

fn status(
    state: ServiceState,
    accept: ServiceControlAccept,
    exit: ServiceExitCode,
    wait: Duration,
) -> ServiceStatus {
    ServiceStatus {
        service_type: SERVICE_TYPE,
        current_state: state,
        controls_accepted: accept,
        exit_code: exit,
        checkpoint: 0,
        process_id: None,
        wait_hint: wait,
    }
}

fn run_service() -> Result<(), Box<dyn std::error::Error>> {
    let (tx, rx) = mpsc::channel::<ServiceEvent>();
    let status_handle = service_control_handler::register(SERVICE_NAME, move |control| {
        let (ev, result) = map_control(control);
        if let Some(ev) = ev {
            let _ = tx.send(ev);
        }
        result
    })?;

    status_handle.set_service_status(status(
        ServiceState::StartPending,
        ServiceControlAccept::empty(),
        ServiceExitCode::Win32(0),
        Duration::from_secs(30),
    ))?;

    let backend = match MsiAcpiBackend::connect() {
        Ok(b) => b,
        Err(e) => {
            let smbios = crate::smbios::read_smbios();
            let mfr = smbios.manufacturer.to_ascii_lowercase();
            let non_msi = !mfr.is_empty() && !mfr.contains("msi") && !mfr.contains("micro-star");
            if non_msi {
                error!(
                    manufacturer = %smbios.manufacturer,
                    model = %smbios.model,
                    "MSI_ACPI is unavailable on non-MSI hardware; stopping cleanly without restart loop: {e}"
                );
                status_handle.set_service_status(status(
                    ServiceState::Stopped,
                    ServiceControlAccept::empty(),
                    ServiceExitCode::Win32(0),
                    Duration::ZERO,
                ))?;
                return Ok(());
            }
            error!("startup failed: {e}");
            status_handle.set_service_status(status(
                ServiceState::Stopped,
                ServiceControlAccept::empty(),
                ServiceExitCode::ServiceSpecific(EXIT_STARTUP_FAILED),
                Duration::ZERO,
            ))?;
            return Err(e.into());
        }
    };
    let mut rt = match DaemonRuntime::start(
        backend,
        Box::new(NativeSensors::new(true)),
        RuntimeOptions::default(),
    ) {
        Ok(rt) => rt,
        Err(e) => {
            error!("startup failed: {e}");
            status_handle.set_service_status(status(
                ServiceState::Stopped,
                ServiceControlAccept::empty(),
                ServiceExitCode::ServiceSpecific(EXIT_STARTUP_FAILED),
                Duration::ZERO,
            ))?;
            return Err(e.into());
        }
    };

    status_handle.set_service_status(status(
        ServiceState::Running,
        ServiceControlAccept::STOP
            | ServiceControlAccept::SHUTDOWN
            | ServiceControlAccept::POWER_EVENT
            | ServiceControlAccept::SESSION_CHANGE,
        ServiceExitCode::Win32(0),
        Duration::ZERO,
    ))?;
    let notifications = PowerNotifications::register(&status_handle);
    info!("service running");

    loop {
        match rx.recv() {
            Ok(ServiceEvent::Stop) | Err(_) => break,
            Ok(ServiceEvent::Presence(ev)) => {
                rt.notify(ev);
                debug!(presence = ?rt.presence(), "presence updated");
            }
        }
    }

    status_handle.set_service_status(status(
        ServiceState::StopPending,
        ServiceControlAccept::empty(),
        ServiceExitCode::Win32(0),
        Duration::from_secs(10),
    ))?;
    drop(notifications);
    rt.shutdown();
    status_handle.set_service_status(status(
        ServiceState::Stopped,
        ServiceControlAccept::empty(),
        ServiceExitCode::Win32(0),
        Duration::ZERO,
    ))?;
    info!("service stopped");
    Ok(())
}

// ---------------------------------------------------------------------------
// install / uninstall
// ---------------------------------------------------------------------------

/// SCM recovery: restart after 5 s, 15 s, 60 s; reset the failure count after a day.
pub fn failure_actions() -> ServiceFailureActions {
    let restart = |secs| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(secs),
    };
    ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 60 * 60)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(5), restart(15), restart(60)]),
    }
}

/// Installs the service (LocalSystem, auto-start) for the current executable
/// and configures failure recovery. Requires elevation.
///
/// Idempotent: if the service already exists, its configuration (binary
/// path, start type, dependencies, description, recovery) is updated in place.
pub fn install() -> windows_service::Result<()> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let exe = std::env::current_exe().map_err(windows_service::Error::Winapi)?;
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: SERVICE_DISPLAY_NAME.into(),
        service_type: SERVICE_TYPE,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.clone(),
        launch_arguments: vec![],
        dependencies: service_dependencies(),
        account_name: None, // LocalSystem
        account_password: None,
    };
    let access = ServiceAccess::CHANGE_CONFIG | ServiceAccess::QUERY_STATUS | ServiceAccess::START;
    let (service, existed) = match manager.create_service(&info, access) {
        Ok(s) => (s, false),
        Err(e) if is_service_exists_err(&e) => {
            let s = manager.open_service(SERVICE_NAME, access)?;
            s.change_config(&info)?;
            (s, true)
        }
        Err(e) => return Err(e),
    };
    service.set_description(SERVICE_DESCRIPTION)?;
    service.update_failure_actions(failure_actions())?;
    // Also restart when the service stops itself with a non-zero exit code.
    service.set_failure_actions_on_non_crash_failures(true)?;
    let data_dir = crate::runtime::default_data_dir();
    let boards_dir = crate::runtime::default_boards_dir();
    crate::state_store::lock_data_dir_acl(&data_dir);
    crate::state_store::lock_data_dir_acl(&boards_dir);
    crate::state_store::lock_data_dir_acl(&boards_dir.join("drafts"));

    if existed {
        info!(exe = %exe.display(), "updated existing service {SERVICE_NAME}");
    } else {
        info!(exe = %exe.display(), "installed service {SERVICE_NAME}");
    }
    Ok(())
}

/// Stops the service if it is running (waiting up to 15 s) and deletes it.
///
/// Idempotent: succeeds without changes when the service is not installed.
pub fn uninstall() -> windows_service::Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let service = match manager.open_service(
        SERVICE_NAME,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
    ) {
        Ok(s) => s,
        Err(e) if is_service_missing_err(&e) => {
            info!("service {SERVICE_NAME} is not installed; nothing to remove");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if service.query_status()?.current_state != ServiceState::Stopped {
        info!("stopping service {SERVICE_NAME}");
        if let Err(e) = service.stop() {
            warn!("stop request failed: {e}");
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        while service.query_status()?.current_state != ServiceState::Stopped {
            if Instant::now() >= deadline {
                warn!("service did not stop within 15 s; deleting anyway (removed once it exits)");
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    service.delete()?;
    info!("uninstalled service {SERVICE_NAME}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_mapping() {
        let (ev, r) = map_control(ServiceControl::Stop);
        assert_eq!(ev, Some(ServiceEvent::Stop));
        assert!(matches!(r, ServiceControlHandlerResult::NoError));
        assert_eq!(
            map_control(ServiceControl::Shutdown).0,
            Some(ServiceEvent::Stop)
        );
        let (ev, r) = map_control(ServiceControl::Interrogate);
        assert!(ev.is_none() && matches!(r, ServiceControlHandlerResult::NoError));
        assert!(matches!(
            map_control(ServiceControl::Pause).1,
            ServiceControlHandlerResult::NotImplemented
        ));

        let p = |s| map_control(ServiceControl::PowerEvent(s)).0;
        assert_eq!(
            p(PowerEventParam::ResumeAutomatic),
            Some(ServiceEvent::Presence(PresenceEvent::ResumeAutomatic))
        );
        assert_eq!(
            p(PowerEventParam::PowerStatusChange),
            Some(ServiceEvent::Presence(PresenceEvent::PowerStatusChanged))
        );
        assert_eq!(
            p(PowerEventParam::PowerSettingChange(
                PowerBroadcastSetting::ConsoleDisplayState(DisplayState::Dimmed)
            )),
            Some(ServiceEvent::Presence(PresenceEvent::DisplayOn(true)))
        );
        assert_eq!(
            p(PowerEventParam::PowerSettingChange(
                PowerBroadcastSetting::ConsoleDisplayState(DisplayState::Off)
            )),
            Some(ServiceEvent::Presence(PresenceEvent::DisplayOn(false)))
        );
        assert_eq!(
            p(PowerEventParam::PowerSettingChange(
                PowerBroadcastSetting::LidSwitchStateChange(LidSwitchStateChange::Closed)
            )),
            Some(ServiceEvent::Presence(PresenceEvent::LidOpen(false)))
        );
        assert_eq!(
            p(PowerEventParam::PowerSettingChange(
                PowerBroadcastSetting::GlobalUserPresence(UserStatus::Inactive)
            )),
            Some(ServiceEvent::Presence(PresenceEvent::UserPresent(false)))
        );
        assert_eq!(p(PowerEventParam::Suspend), None);
    }

    #[test]
    fn depends_on_wmi_and_skips_session_presence() {
        assert_eq!(
            service_dependencies(),
            vec![ServiceDependency::Service(OsString::from("Winmgmt"))]
        );
        let names: Vec<&str> = POWER_SETTINGS.iter().map(|(n, _)| *n).collect();
        assert!(!names.contains(&"GUID_SESSION_USER_PRESENCE"));
        assert!(names.contains(&"GUID_GLOBAL_USER_PRESENCE"));
        assert!(names.contains(&"GUID_CONSOLE_DISPLAY_STATE"));
        assert!(names.contains(&"GUID_LIDSWITCH_STATE_CHANGE"));
    }

    #[test]
    fn scm_error_classification() {
        let win = |code| windows_service::Error::Winapi(std::io::Error::from_raw_os_error(code));

        assert!(is_service_exists_err(&win(ERROR_SERVICE_EXISTS)));
        assert!(!is_service_exists_err(&win(ERROR_SERVICE_DOES_NOT_EXIST)));
        assert!(!is_service_exists_err(&win(5))); // ERROR_ACCESS_DENIED

        assert!(is_service_missing_err(&win(ERROR_SERVICE_DOES_NOT_EXIST)));
        assert!(!is_service_missing_err(&win(ERROR_SERVICE_EXISTS)));
        assert!(!is_service_missing_err(&win(5)));

        // Non-OS errors never match.
        let other = windows_service::Error::Winapi(std::io::Error::other("not an OS error"));
        assert!(!is_service_exists_err(&other));
        assert!(!is_service_missing_err(&other));
    }

    #[test]
    fn recovery_policy() {
        let f = failure_actions();
        let actions = f.actions.unwrap();
        assert_eq!(
            actions
                .iter()
                .map(|a| a.delay.as_secs())
                .collect::<Vec<_>>(),
            vec![5, 15, 60]
        );
        assert!(actions
            .iter()
            .all(|a| a.action_type == ServiceActionType::Restart));
        assert_eq!(
            f.reset_period,
            ServiceFailureResetPeriod::After(Duration::from_secs(86_400))
        );
    }
}
