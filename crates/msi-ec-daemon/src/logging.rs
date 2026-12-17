//! Tracing setup: rolling daily files in service mode, stderr in console mode.
//!
//! The filter honours `RUST_LOG` and defaults to `info`.

use std::path::Path;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

/// Log file name prefix inside the log directory (`msi-oxide-ec.log.YYYY-MM-DD`).
pub const LOG_FILE_PREFIX: &str = "msi-oxide-ec.log";

fn filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"))
}

/// Human-readable, coloured logging to stderr (`--console`).
pub fn init_console_logging() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter())
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_thread_names(true)
        .try_init();
}

/// Daily-rolling log files in `dir`. Keep the returned guard alive for the
/// life of the process so buffered lines are flushed.
pub fn init_file_logging(dir: &Path) -> Option<WorkerGuard> {
    if let Err(e) = std::fs::create_dir_all(dir) {
        // Nothing to log to yet; the SCM records the failure if we die.
        eprintln!("cannot create log dir {}: {e}", dir.display());
        return None;
    }
    let appender = tracing_appender::rolling::daily(dir, LOG_FILE_PREFIX);
    let (writer, guard) = tracing_appender::non_blocking(appender);
    tracing_subscriber::fmt()
        .with_env_filter(filter())
        .with_writer(writer)
        .with_ansi(false)
        .with_thread_names(true)
        .try_init()
        .ok()?;
    Some(guard)
}

/// File logging into `%ProgramData%\msi-oxide-ec\logs`.
#[cfg(windows)]
pub fn init_service_logging() -> Option<WorkerGuard> {
    init_file_logging(&crate::runtime::default_log_dir())
}
