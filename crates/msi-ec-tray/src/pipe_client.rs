//! Zero-admin Named Pipe client for `msi-ec-tray`.
//!
//! Opens `\\.\pipe\msi-oxide-ec` with `GENERIC_READ | FILE_WRITE_DATA` and
//! `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`, matching the daemon's
//! hardened SDDL so non-admin user-session processes connect without UAC.

use std::fmt;
use std::io::{self, Read, Write};
use std::time::Duration;

use msi_ec_protocol::{decode_line, encode_line, Request, Response, MAX_LINE_BYTES};

pub const PIPE_PREFIX: &str = r"\\.\pipe\";
/// How long to wait for a free pipe instance before reporting
/// [`PipeError::Busy`]; generous because a busy daemon is alive, just slow.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum PipeError {
    InvalidPipeName(String),
    NotRunning(String),
    AccessDenied(String),
    Busy(String, Duration),
    Disconnected,
    ResponseTooLong,
    BadResponse(String),
    Io(io::Error),
}

impl fmt::Display for PipeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipeError::InvalidPipeName(p) => {
                write!(f, "invalid pipe name '{p}': must start with {PIPE_PREFIX}")
            }
            PipeError::NotRunning(p) => {
                write!(f, "msi-oxide-ec daemon is not running ({p})")
            }
            PipeError::AccessDenied(p) => {
                write!(f, "access denied opening {p}")
            }
            PipeError::Busy(p, t) => {
                write!(f, "pipe {p} stayed busy for {:.1}s", t.as_secs_f64())
            }
            PipeError::Disconnected => write!(f, "daemon closed pipe without answering"),
            PipeError::ResponseTooLong => {
                write!(f, "response exceeded {MAX_LINE_BYTES} bytes")
            }
            PipeError::BadResponse(e) => write!(f, "invalid daemon response: {e}"),
            PipeError::Io(e) => write!(f, "pipe I/O error: {e}"),
        }
    }
}

impl std::error::Error for PipeError {}

impl PipeError {
    /// The daemon is running but every pipe instance stayed busy: retry
    /// rather than reporting the service as down.
    pub fn is_busy(&self) -> bool {
        matches!(self, PipeError::Busy(..))
    }
}

/// A failed [`call_ok_typed`], keeping "busy" distinguishable from every
/// other failure (not running, access denied, I/O, daemon error reply).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The daemon's pipe stayed busy (see [`PipeError::is_busy`]).
    Busy(String),
    /// Any other failure, as a human-readable message.
    Failed(String),
}

impl ClientError {
    pub fn is_busy(&self) -> bool {
        matches!(self, ClientError::Busy(_))
    }

    pub fn message(&self) -> &str {
        match self {
            ClientError::Busy(m) | ClientError::Failed(m) => m,
        }
    }

    pub fn into_message(self) -> String {
        match self {
            ClientError::Busy(m) | ClientError::Failed(m) => m,
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ClientError {}

impl From<PipeError> for ClientError {
    fn from(e: PipeError) -> Self {
        if e.is_busy() {
            ClientError::Busy(e.to_string())
        } else {
            ClientError::Failed(e.to_string())
        }
    }
}

impl From<io::Error> for PipeError {
    fn from(e: io::Error) -> Self {
        PipeError::Io(e)
    }
}

pub fn validate_pipe_name(name: &str) -> Result<(), PipeError> {
    let ok = name.len() > PIPE_PREFIX.len()
        && name.is_char_boundary(PIPE_PREFIX.len())
        && name[..PIPE_PREFIX.len()].eq_ignore_ascii_case(PIPE_PREFIX)
        && !name[PIPE_PREFIX.len()..].contains('\0');
    if ok {
        Ok(())
    } else {
        Err(PipeError::InvalidPipeName(name.to_owned()))
    }
}

fn read_line<R: Read>(r: &mut R) -> Result<Vec<u8>, PipeError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        let n = match r.read(&mut chunk) {
            Ok(0) => return Err(PipeError::Disconnected),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(109) => {
                return Err(PipeError::Disconnected);
            }
            Err(e) => return Err(e.into()),
        };
        let data = &chunk[..n];
        if let Some(pos) = data.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&data[..pos]);
            if buf.len() > MAX_LINE_BYTES {
                return Err(PipeError::ResponseTooLong);
            }
            return Ok(buf);
        }
        buf.extend_from_slice(data);
        if buf.len() > MAX_LINE_BYTES {
            return Err(PipeError::ResponseTooLong);
        }
    }
}

fn exchange<S: Read + Write>(stream: &mut S, req: &Request) -> Result<Response, PipeError> {
    let line = encode_line(req).map_err(|e| PipeError::Io(io::Error::other(e)))?;
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let raw = read_line(stream)?;
    let text = std::str::from_utf8(&raw).map_err(|e| PipeError::BadResponse(e.to_string()))?;
    decode_line(text).map_err(|e| PipeError::BadResponse(e.to_string()))
}

#[cfg(windows)]
pub fn connect_and_call(
    pipe: &str,
    busy_timeout: Duration,
    req: &Request,
) -> Result<Response, PipeError> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use std::time::Instant;
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_PIPE_BUSY,
        GENERIC_READ, WIN32_ERROR,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_NONE, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    };
    use windows::Win32::System::Pipes::WaitNamedPipeW;

    validate_pipe_name(pipe)?;
    let wide = HSTRING::from(pipe);
    // Do NOT pass GENERIC_WRITE: it includes FILE_CREATE_PIPE_INSTANCE which is admin-only.
    let access = GENERIC_READ.0 | FILE_WRITE_DATA.0;
    let deadline = Instant::now() + busy_timeout;
    let is = |e: &windows::core::Error, c: WIN32_ERROR| e.code() == c.to_hresult();

    loop {
        // SAFETY: `wide` is NUL-terminated and outlives the call; SQOS_IDENTIFICATION prevents impersonation.
        let res = unsafe {
            CreateFileW(
                &wide,
                access,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        };
        match res {
            Ok(h) => {
                // SAFETY: `h` is a newly opened valid handle owned by us.
                let owned = unsafe { OwnedHandle::from_raw_handle(h.0) };
                let mut stream = std::fs::File::from(owned);
                return exchange(&mut stream, req);
            }
            Err(e) if is(&e, ERROR_PIPE_BUSY) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(PipeError::Busy(pipe.to_owned(), busy_timeout));
                }
                let ms = left.as_millis().clamp(1, u32::MAX as u128 - 1) as u32;
                // SAFETY: `wide` is a valid NUL-terminated string.
                let _ = unsafe { WaitNamedPipeW(&wide, ms) };
            }
            Err(e) if is(&e, ERROR_FILE_NOT_FOUND) || is(&e, ERROR_PATH_NOT_FOUND) => {
                return Err(PipeError::NotRunning(pipe.to_owned()));
            }
            Err(e) if is(&e, ERROR_ACCESS_DENIED) => {
                return Err(PipeError::AccessDenied(pipe.to_owned()));
            }
            Err(e) => return Err(PipeError::Io(io::Error::from_raw_os_error(e.code().0))),
        }
    }
}

#[cfg(not(windows))]
pub fn connect_and_call(
    pipe: &str,
    _busy_timeout: Duration,
    _req: &Request,
) -> Result<Response, PipeError> {
    validate_pipe_name(pipe)?;
    Err(PipeError::NotRunning(pipe.to_owned()))
}

/// Sends a request and surfaces `Response::Error` as `Err`, keeping a busy
/// pipe distinguishable via [`ClientError::is_busy`].
pub fn call_ok_typed(pipe: &str, req: &Request) -> Result<Response, ClientError> {
    match connect_and_call(pipe, DEFAULT_BUSY_TIMEOUT, req)? {
        Response::Error(err) => Err(ClientError::Failed(err.to_string())),
        other => Ok(other),
    }
}

/// Sends a request and surfaces `Response::Error` as `Err(String)`.
pub fn call_ok(pipe: &str, req: &Request) -> Result<Response, String> {
    call_ok_typed(pipe, req).map_err(ClientError::into_message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_is_distinguishable_from_not_running() {
        let busy = PipeError::Busy(r"\\.\pipe\x".into(), DEFAULT_BUSY_TIMEOUT);
        assert!(busy.is_busy());
        let e = ClientError::from(busy);
        assert!(e.is_busy());
        assert!(e.message().contains("busy"), "{e}");

        let down = ClientError::from(PipeError::NotRunning(r"\\.\pipe\x".into()));
        assert!(!down.is_busy());
        assert!(down.to_string().contains("not running"), "{down}");
        assert!(!PipeError::Disconnected.is_busy());
        assert_eq!(DEFAULT_BUSY_TIMEOUT, Duration::from_secs(5));
    }

    #[test]
    fn validates_local_pipe_paths_only() {
        assert!(validate_pipe_name(r"\\.\pipe\msi-oxide-ec").is_ok());
        assert!(validate_pipe_name(r"\\server\pipe\msi-oxide-ec").is_err());
        assert!(validate_pipe_name(r"C:\temp\foo").is_err());
        assert!(validate_pipe_name(r"\\.\pipe\").is_err());
    }
}
