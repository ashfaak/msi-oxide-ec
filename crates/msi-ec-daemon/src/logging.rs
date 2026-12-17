//! Tracing setup: rolling daily files in service mode, stderr in console mode.
//!
//! The filter honours `RUST_LOG` and defaults to `info`.

use std::path::Path;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{InitError, RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

/// Log file name prefix inside the log directory (`msi-oxide-ec.log.YYYY-MM-DD`).
pub const LOG_FILE_PREFIX: &str = "msi-oxide-ec.log";

/// Daily log files kept before the oldest is deleted (~two weeks).
pub const MAX_LOG_FILES: usize = 14;

fn build_appender(dir: &Path) -> Result<RollingFileAppender, InitError> {
    RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(LOG_FILE_PREFIX)
        .max_log_files(MAX_LOG_FILES)
        .build(dir)
}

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
    let appender = match build_appender(dir) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("cannot create log appender in {}: {e}", dir.display());
            return None;
        }
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_appender_builds_in_temp_dir() {
        let dir =
            std::env::temp_dir().join(format!("msi-oxide-ec-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Drop the appender (closing its file) before cleaning up.
        let built = build_appender(&dir).map(drop);
        let _ = std::fs::remove_dir_all(&dir);
        built.unwrap();
    }
}
