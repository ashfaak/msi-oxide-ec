//! `msi-ec-daemon` entry point.
//!
//! * no arguments: run under the Windows Service Control Manager.
//! * `--console [--mock] [--pipe NAME] [--config PATH]`: run in the foreground
//!   until Ctrl-C, logging to stderr.
//! * `install` / `uninstall`: register / remove the `msi-oxide-ec` service.
//! * `probe [--verify-writes] [--out-toml PATH] [--out-md PATH]`: standalone
//!   hardware probe for bringing up new boards.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "msi-ec-daemon",
    version,
    about = "msi-oxide-ec EC control daemon"
)]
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
    /// Revert any persisted top-up, remove state.json, disable Cooler Boost,
    /// and restore EC Auto fan mode. Requires elevation.
    ResetEc,
    /// Probe this laptop's EC and print a Markdown hardware report plus a
    /// draft board profile. Read-only unless --verify-writes. Requires
    /// elevation (direct MSI_ACPI access); `msi-ec probe` asks the running
    /// daemon instead and needs no admin rights.
    Probe {
        /// Also run a reversible write test on 0xD2 (Shift) and 0x78 (top
        /// curve point); the original bytes are always restored. Stop the
        /// msi-oxide-ec service first so it does not race the test.
        #[arg(long)]
        verify_writes: bool,
        /// Write the draft `boards/<board>.toml` here.
        #[arg(long, value_name = "PATH")]
        out_toml: Option<PathBuf>,
        /// Write the Markdown hardware report here.
        #[arg(long, value_name = "PATH")]
        out_md: Option<PathBuf>,
    },
    /// Offline onboarding maintenance (use when the service is stopped).
    Onboard {
        /// Restore EC Auto fan mode (matching the firmware via the draft
        /// profile), then remove `boards/drafts/*.toml`.
        #[arg(long)]
        revert: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    imp::run(cli)
}

#[cfg(windows)]
mod imp {
    use std::sync::mpsc;
    use std::sync::OnceLock;

    use msi_ec_core::{
        run_probe_readonly, run_probe_with_write_check, ControllerConfig, EcBackend, MsiAcpiBackend,
    };
    use msi_ec_daemon::runtime::{self, seeded_mock_backend, DaemonRuntime, RuntimeOptions};
    use msi_ec_daemon::telemetry::{NativeSensors, OsSensors};
    use msi_ec_daemon::{logging, service, smbios};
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
            Some(Command::ResetEc) => {
                logging::init_console_logging();
                report(reset_ec())
            }
            Some(Command::Probe {
                verify_writes,
                out_toml,
                out_md,
            }) => {
                logging::init_console_logging();
                report(probe(verify_writes, out_toml, out_md))
            }
            Some(Command::Onboard { revert }) => {
                logging::init_console_logging();
                if revert {
                    report(onboard_revert())
                } else {
                    report(Err(
                        "use `msi-ec onboard` while the daemon is running, or `--revert` when stopped".into(),
                    ))
                }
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

    fn reset_ec() -> Result<(), String> {
        let backend = MsiAcpiBackend::connect().map_err(|e| {
            format!("cannot open MSI_ACPI backend: {e} (run from an elevated prompt)")
        })?;
        runtime::reset_ec_with_backend(
            backend,
            Some(&runtime::default_boards_dir()),
            Some(&runtime::default_state_path()),
            ControllerConfig::HARDWARE,
        )
        .map_err(|e| format!("reset-ec failed: {e}"))?;
        info!("EC reset to firmware Auto mode and persisted top-up state cleared");
        Ok(())
    }

    /// Whether a daemon serves the pipe. Opened with SQOS = Identification
    /// (like the CLI / tray clients), so a process squatting the pipe name
    /// can never impersonate this elevated caller.
    fn is_daemon_pipe_running() -> bool {
        use windows::core::HSTRING;
        use windows::Win32::Foundation::{
            CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_READ,
        };
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_SHARE_NONE, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION,
            SECURITY_SQOS_PRESENT,
        };

        let wide = HSTRING::from(msi_ec_protocol::PIPE_NAME);
        // SAFETY: `wide` is a valid NUL-terminated string that outlives the call.
        let r = unsafe {
            CreateFileW(
                &wide,
                GENERIC_READ.0 | FILE_WRITE_DATA.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match r {
            Ok(h) => {
                // SAFETY: CreateFileW returned a handle we own.
                let _ = unsafe { CloseHandle(h) };
                true
            }
            // Busy / access denied etc. still mean the pipe exists.
            Err(e) => {
                e.code() != ERROR_FILE_NOT_FOUND.to_hresult()
                    && e.code() != ERROR_PATH_NOT_FOUND.to_hresult()
            }
        }
    }

    fn onboard_revert() -> Result<(), String> {
        if is_daemon_pipe_running() {
            return Err(
                "msi-oxide-ec service is running; run `msi-ec onboard --revert` instead".into(),
            );
        }
        let backend = MsiAcpiBackend::connect().map_err(|e| {
            format!("cannot open MSI_ACPI backend: {e} (run from an elevated prompt)")
        });
        let boards_dir = runtime::default_boards_dir();
        let removed = match backend {
            Ok(b) => runtime::offline_onboard_revert_with_backend(
                b,
                &boards_dir,
                Some(&runtime::default_state_path()),
                ControllerConfig::HARDWARE,
            )?,
            Err(e) => {
                // Without EC access only the stale drafts can be removed.
                let removed = runtime::remove_onboarding_drafts(&boards_dir);
                return Err(format!(
                    "{e}; EC Auto was NOT confirmed (removed {} draft file(s))",
                    removed.len()
                ));
            }
        };
        info!(
            removed = removed.len(),
            "EC reset to firmware Auto mode; onboarding drafts removed"
        );
        Ok(())
    }

    fn probe(
        verify_writes: bool,
        out_toml: Option<PathBuf>,
        out_md: Option<PathBuf>,
    ) -> Result<(), String> {
        if is_daemon_pipe_running() {
            return Err(
                "msi-oxide-ec service is running; use `msi-ec probe` or `msi-ec onboard` so only the service accesses MSI_ACPI".into(),
            );
        }
        let backend = MsiAcpiBackend::connect().map_err(|e| {
            format!("cannot open MSI_ACPI backend: {e} (run from an elevated prompt)")
        })?;
        let smbios = smbios::read_smbios();
        let report = if verify_writes {
            info!("probe: read + reversible write test on 0xD2 / 0x78");
            run_probe_with_write_check(&backend, smbios)
        } else {
            run_probe_readonly(&backend, smbios)
        }
        .map_err(|e| format!("probe failed: {e}"))?;
        let draft = report.to_draft_toml();
        let markdown = report.to_markdown_report();
        if let Some(p) = &out_toml {
            std::fs::write(p, &draft).map_err(|e| format!("cannot write {}: {e}", p.display()))?;
            info!("draft board profile written to {}", p.display());
        }
        if let Some(p) = &out_md {
            std::fs::write(p, &markdown)
                .map_err(|e| format!("cannot write {}: {e}", p.display()))?;
            info!("Markdown report written to {}", p.display());
        }
        print!("{markdown}");
        if out_toml.is_none() {
            info!(
                "save the draft with --out-toml boards\\{}.toml, or drop it into {} to test it",
                report.slug(),
                runtime::default_boards_dir().display()
            );
        }
        if report.write_checks.iter().any(|c| !c.restored()) {
            return Err(
                "a probe register did not read back its original value after restore".into(),
            );
        }
        Ok(())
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
            // Real hotkeys must not be "adopted" into a fake EC.
            opts.watch_msi_events = false;
            // A fake top-up must never be resumed by the real daemon.
            opts.state_path = None;
            serve(
                seeded_mock_backend(),
                Box::new(NativeSensors::new(false)),
                opts,
            )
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

    fn serve<B: EcBackend + 'static>(
        backend: B,
        sensors: Box<dyn OsSensors>,
        opts: RuntimeOptions,
    ) -> ExitCode {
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
        info!(
            pipe = rt.pipe_name().unwrap_or_default(),
            "running; press Ctrl-C to stop"
        );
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
