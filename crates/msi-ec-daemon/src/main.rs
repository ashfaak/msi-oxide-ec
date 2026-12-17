//! `msi-ec-daemon` entry point.
//!
//! * no arguments: run under the Windows Service Control Manager.
//! * `--console [--mock] [--pipe NAME] [--config PATH]`: run in the foreground
//!   until Ctrl-C, logging to stderr.
//! * `install` / `uninstall`: register / remove the `msi-oxide-ec` service.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "msi-ec-daemon", version, about = "msi-oxide-ec EC control daemon")]
struct Cli {
    /// Run interactively in the foreground instead of as a Windows Service.
    #[arg(long)]
    console: bool,
    /// Use an in-memory mock EC instead of MSI_ACPI (implies no WMI battery rate).
    #[arg(long, requires = "console")]
    mock: bool,
    /// Named Pipe path to serve (default `\\.\pipe\msi-oxide-ec`).
    #[arg(long, value_name = "NAME", requires = "console")]
    pipe: Option<String>,
    /// Config file (default `%ProgramData%\msi-oxide-ec\config.toml`).
    #[arg(long, value_name = "PATH", requires = "console")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Install the msi-oxide-ec Windows Service (LocalSystem, auto-start). Requires elevation.
    Install,
    /// Stop and delete the msi-oxide-ec Windows Service. Requires elevation.
    Uninstall,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    imp::run(cli)
}

#[cfg(windows)]
mod imp {
    use std::sync::mpsc;
    use std::sync::OnceLock;

    use msi_ec_core::{ControllerConfig, EcBackend, MsiAcpiBackend};
    use msi_ec_daemon::runtime::{seeded_mock_backend, DaemonRuntime, RuntimeOptions};
    use msi_ec_daemon::telemetry::{NativeSensors, OsSensors};
    use msi_ec_daemon::{logging, service};
    use tracing::{error, info};
    use windows::core::BOOL;
    use windows::Win32::System::Console::SetConsoleCtrlHandler;

    use super::*;

    /// `ERROR_FAILED_SERVICE_CONTROLLER_CONNECT`: not started by the SCM.
    const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;

    static CTRL_C: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();

    unsafe extern "system" fn console_ctrl_handler(_ctrl_type: u32) -> BOOL {
        if let Some(tx) = CTRL_C.get() {
            let _ = tx.try_send(());
        }
        // Handled: don't let the default handler kill us before cleanup.
        true.into()
    }

    pub fn run(cli: Cli) -> ExitCode {
        match cli.command {
            Some(Command::Install) => {
                logging::init_console_logging();
                report(service::install().map_err(|e| e.to_string()))
            }
            Some(Command::Uninstall) => {
                logging::init_console_logging();
                report(service::uninstall().map_err(|e| e.to_string()))
            }
            None if cli.console => console(cli),
            None => match service::run_dispatcher() {
                Ok(()) => ExitCode::SUCCESS,
                Err(windows_service::Error::Winapi(e))
                    if e.raw_os_error() == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) =>
                {
                    eprintln!(
                        "msi-ec-daemon was not started by the Service Control Manager.\n\
                         Use `msi-ec-daemon --console` to run interactively, or\n\
                         `msi-ec-daemon install` (elevated) to install the service."
                    );
                    ExitCode::from(2)
                }
                Err(e) => {
                    eprintln!("service dispatcher failed: {e}");
                    ExitCode::FAILURE
                }
            },
        }
    }

    fn report(r: Result<(), String>) -> ExitCode {
        match r {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                error!("{e}");
                ExitCode::FAILURE
            }
        }
    }

    fn console(cli: Cli) -> ExitCode {
        logging::init_console_logging();
        let mut opts = RuntimeOptions::default();
        if let Some(p) = cli.pipe {
            opts.pipe_name = p;
        }
        if let Some(c) = cli.config {
            opts.config_path = c;
        }
        if cli.mock {
            info!("console mode with MOCK EC backend");
            opts.controller_config = ControllerConfig::IMMEDIATE;
            serve(seeded_mock_backend(), Box::new(NativeSensors::new(false)), opts)
        } else {
            match MsiAcpiBackend::connect() {
                Ok(b) => serve(b, Box::new(NativeSensors::new(true)), opts),
                Err(e) => {
                    error!("cannot open MSI_ACPI backend: {e} (try --mock)");
                    ExitCode::FAILURE
                }
            }
        }
    }

    fn serve<B: EcBackend + 'static>(backend: B, sensors: Box<dyn OsSensors>, opts: RuntimeOptions) -> ExitCode {
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let _ = CTRL_C.set(tx);
        // SAFETY: registers a plain extern "system" fn with static lifetime.
        if let Err(e) = unsafe { SetConsoleCtrlHandler(Some(console_ctrl_handler), true) } {
            error!("SetConsoleCtrlHandler failed: {e}");
        }
        let mut rt = match DaemonRuntime::start(backend, sensors, opts) {
            Ok(rt) => rt,
            Err(e) => {
                error!("startup failed: {e}");
                return ExitCode::FAILURE;
            }
        };
        info!(pipe = rt.pipe_name().unwrap_or_default(), "running; press Ctrl-C to stop");
        let _ = rx.recv();
        info!("Ctrl-C received");
        rt.shutdown();
        ExitCode::SUCCESS
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub fn run(_cli: Cli) -> ExitCode {
        eprintln!("msi-ec-daemon only runs on Windows");
        ExitCode::FAILURE
    }
}
