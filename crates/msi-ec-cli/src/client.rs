//! Zero-admin Named Pipe client.
//!
//! Opens the daemon's pipe with `GENERIC_READ | FILE_WRITE_DATA` — exactly the
//! rights its DACL grants ordinary interactive/authenticated users, so no
//! elevation is needed — and speaks newline-delimited JSON: one [`Request`]
//! line out, one [`Response`] line back, bounded by [`MAX_LINE_BYTES`].

use std::fmt;
use std::io::{self, Read, Write};
use std::time::Duration;

use msi_ec_protocol::{decode_line, encode_line, Request, Response, MAX_LINE_BYTES};

/// Required prefix of a local Named Pipe path.
pub const PIPE_PREFIX: &str = r"\\.\pipe\";

/// How long to wait for a free pipe instance when the daemon is busy.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

/// Everything that can go wrong talking to the daemon.
#[derive(Debug)]
pub enum ClientError {
    /// `--pipe` is not a `\\.\pipe\...` path.
    InvalidPipeName(String),
    /// `ERROR_FILE_NOT_FOUND`: nobody is serving the pipe.
    NotRunning(String),
    /// `ERROR_ACCESS_DENIED`.
    AccessDenied(String),
    /// Every instance stayed busy for the whole timeout.
    Busy(String, Duration),
    /// The daemon closed the connection before answering.
    Disconnected,
    /// The response line exceeded [`MAX_LINE_BYTES`].
    ResponseTooLong,
    /// The response was not a valid [`Response`].
    BadResponse(String),
    Io(io::Error),
}

impl ClientError {
    /// Stable machine-readable code for `--json` output.
    pub fn code(&self) -> &'static str {
        match self {
            ClientError::InvalidPipeName(_) => "invalid_pipe_name",
            ClientError::NotRunning(_) => "daemon_not_running",
            ClientError::AccessDenied(_) => "access_denied",
            ClientError::Busy(..) => "pipe_busy",
            ClientError::Disconnected => "disconnected",
            ClientError::ResponseTooLong => "response_too_long",
            ClientError::BadResponse(_) => "bad_response",
            ClientError::Io(_) => "io",
        }
    }
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::InvalidPipeName(p) => {
                write!(
                    f,
                    "invalid pipe name '{p}': it must start with {PIPE_PREFIX}"
                )
            }
            ClientError::NotRunning(p) => write!(
                f,
                "the msi-oxide-ec daemon is not running (nothing is listening on {p}).\n\
                 Start it with `msi-ec-daemon --console` (or start the installed `msi-ec-daemon` \
                 Windows service), then try again."
            ),
            ClientError::AccessDenied(p) => write!(
                f,
                "access denied opening {p}.\n\
                 The daemon's pipe admits interactive and authenticated users; make sure you are \
                 connecting to the real msi-oxide-ec daemon and not from a restricted context \
                 (e.g. a network logon or a sandboxed process)."
            ),
            ClientError::Busy(p, t) => write!(
                f,
                "the daemon is busy: no free instance of {p} within {:.1}s. Try again.",
                t.as_secs_f64()
            ),
            ClientError::Disconnected => {
                write!(f, "the daemon closed the connection without answering")
            }
            ClientError::ResponseTooLong => {
                write!(f, "the daemon's response exceeded {MAX_LINE_BYTES} bytes")
            }
            ClientError::BadResponse(e) => write!(f, "could not parse the daemon's response: {e}"),
            ClientError::Io(e) => write!(f, "pipe I/O error: {e}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        ClientError::Io(e)
    }
}

/// Rejects anything that is not a local Named Pipe path, so `--pipe` can never
/// be used to open an arbitrary file or a remote (`\\host\pipe\...`) server.
pub fn validate_pipe_name(name: &str) -> Result<(), ClientError> {
    let ok = name.len() > PIPE_PREFIX.len()
        && name.is_char_boundary(PIPE_PREFIX.len())
        && name[..PIPE_PREFIX.len()].eq_ignore_ascii_case(PIPE_PREFIX)
        && !name[PIPE_PREFIX.len()..].contains('\0');
    if ok {
        Ok(())
    } else {
        Err(ClientError::InvalidPipeName(name.to_owned()))
    }
}

/// Sends one request line and reads exactly one response line.
pub fn exchange<S: Read + Write>(stream: &mut S, req: &Request) -> Result<Response, ClientError> {
    let line = encode_line(req).map_err(|e| ClientError::Io(io::Error::other(e)))?;
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    let resp = read_line(stream)?;
    let text = std::str::from_utf8(&resp).map_err(|e| ClientError::BadResponse(e.to_string()))?;
    decode_line(text).map_err(|e| ClientError::BadResponse(e.to_string()))
}

/// Reads up to (not including) the next `\n`, refusing lines over
/// [`MAX_LINE_BYTES`]. Bytes after the newline in the same chunk are
/// discarded; that is safe because the daemon answers each request with
/// exactly one line and we never pipeline requests.
fn read_line<R: Read>(r: &mut R) -> Result<Vec<u8>, ClientError> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        let n = match r.read(&mut chunk) {
            Ok(0) => return Err(ClientError::Disconnected),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // ERROR_BROKEN_PIPE (109): server closed its end.
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(109) => {
                return Err(ClientError::Disconnected)
            }
            Err(e) => return Err(e.into()),
        };
        let data = &chunk[..n];
        if let Some(pos) = data.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&data[..pos]);
            if buf.len() > MAX_LINE_BYTES {
                return Err(ClientError::ResponseTooLong);
            }
            return Ok(buf);
        }
        buf.extend_from_slice(data);
        if buf.len() > MAX_LINE_BYTES {
            return Err(ClientError::ResponseTooLong);
        }
    }
}

// ---------------------------------------------------------------------------
// Win32 connection
// ---------------------------------------------------------------------------

/// A connected pipe; may carry several sequential request/response pairs.
#[derive(Debug)]
pub struct PipeClient {
    stream: std::fs::File,
}

impl PipeClient {
    pub fn call(&mut self, req: &Request) -> Result<Response, ClientError> {
        exchange(&mut self.stream, req)
    }
}

#[cfg(windows)]
pub fn connect(pipe: &str, busy_timeout: Duration) -> Result<PipeClient, ClientError> {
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
    // No GENERIC_WRITE: it would also request FILE_CREATE_PIPE_INSTANCE,
    // which the daemon's DACL (rightly) refuses to non-admins.
    let access = GENERIC_READ.0 | FILE_WRITE_DATA.0;
    let deadline = Instant::now() + busy_timeout;
    let is = |e: &windows::core::Error, c: WIN32_ERROR| e.code() == c.to_hresult();

    loop {
        // SAFETY: `wide` is a valid NUL-terminated string that outlives the call.
        // SQOS = Identification: a process squatting the pipe name could
        // identify us but never impersonate us.
        let r = unsafe {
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
        match r {
            Ok(h) => {
                // SAFETY: CreateFileW returned a fresh handle that we now own.
                let owned = unsafe { OwnedHandle::from_raw_handle(h.0) };
                return Ok(PipeClient {
                    stream: std::fs::File::from(owned),
                });
            }
            Err(e) if is(&e, ERROR_PIPE_BUSY) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(ClientError::Busy(pipe.to_owned(), busy_timeout));
                }
                let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(1);
                // SAFETY: valid NUL-terminated name. Whatever the outcome
                // (free instance, timeout, server gone), retry CreateFileW,
                // which reports the precise state.
                let _ = unsafe { WaitNamedPipeW(&wide, ms) };
            }
            Err(e) if is(&e, ERROR_FILE_NOT_FOUND) || is(&e, ERROR_PATH_NOT_FOUND) => {
                return Err(ClientError::NotRunning(pipe.to_owned()))
            }
            Err(e) if is(&e, ERROR_ACCESS_DENIED) => {
                return Err(ClientError::AccessDenied(pipe.to_owned()))
            }
            Err(e) => {
                return Err(ClientError::Io(io::Error::from_raw_os_error(
                    e.code().0 & 0xFFFF,
                )))
            }
        }
    }
}

#[cfg(not(windows))]
pub fn connect(pipe: &str, _busy_timeout: Duration) -> Result<PipeClient, ClientError> {
    validate_pipe_name(pipe)?;
    Err(ClientError::Io(io::Error::new(
        io::ErrorKind::Unsupported,
        "msi-ec only runs on Windows",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use msi_ec_protocol::error_codes;
    use std::io::Cursor;

    /// In-memory duplex: reads from `input`, records writes.
    struct Fake {
        input: Cursor<Vec<u8>>,
        written: Vec<u8>,
        max_read: usize,
    }

    impl Fake {
        fn new(input: impl Into<Vec<u8>>) -> Self {
            Fake {
                input: Cursor::new(input.into()),
                written: Vec::new(),
                max_read: usize::MAX,
            }
        }
    }

    impl Read for Fake {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.max_read);
            self.input.read(&mut buf[..n])
        }
    }

    impl Write for Fake {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn exchange_writes_one_line_and_reads_one_response() {
        let mut s = Fake::new(msi_ec_protocol::encode_line(&Response::pong()).unwrap());
        let r = exchange(&mut s, &Request::Ping).unwrap();
        assert_eq!(r, Response::pong());
        assert_eq!(s.written, b"{\"type\":\"ping\"}\n");
    }

    #[test]
    fn exchange_handles_fragmented_reads_and_crlf() {
        let mut s = Fake::new("{\"type\":\"error\",\"code\":\"backend\",\"message\":\"x\"}\r\n");
        s.max_read = 3;
        let r = exchange(&mut s, &Request::GetStatus).unwrap();
        assert_eq!(r, Response::error(error_codes::BACKEND, "x"));
    }

    #[test]
    fn exchange_eof_is_disconnected() {
        assert!(matches!(
            exchange(&mut Fake::new(""), &Request::Ping),
            Err(ClientError::Disconnected)
        ));
        // Partial line then EOF.
        assert!(matches!(
            exchange(&mut Fake::new("{\"type\":"), &Request::Ping),
            Err(ClientError::Disconnected)
        ));
    }

    #[test]
    fn exchange_enforces_max_line_bytes() {
        let mut big = vec![b'x'; MAX_LINE_BYTES + 1];
        big.push(b'\n');
        assert!(matches!(
            exchange(&mut Fake::new(big), &Request::Ping),
            Err(ClientError::ResponseTooLong)
        ));
        // Unterminated, also over the limit: must stop reading, not buffer forever.
        let endless = vec![b'x'; MAX_LINE_BYTES * 3];
        assert!(matches!(
            exchange(&mut Fake::new(endless), &Request::Ping),
            Err(ClientError::ResponseTooLong)
        ));
    }

    #[test]
    fn exchange_rejects_bad_json() {
        let e = exchange(&mut Fake::new("{\"type\":\"nope\"}\n"), &Request::Ping).unwrap_err();
        assert!(matches!(e, ClientError::BadResponse(_)), "{e:?}");
        let e = exchange(&mut Fake::new(vec![0xFF, 0xFE, b'\n']), &Request::Ping).unwrap_err();
        assert!(matches!(e, ClientError::BadResponse(_)), "{e:?}");
    }

    #[test]
    fn pipe_name_validation() {
        assert!(validate_pipe_name(msi_ec_protocol::PIPE_NAME).is_ok());
        assert!(validate_pipe_name(r"\\.\PIPE\other").is_ok());
        for bad in [
            "",
            r"\\.\pipe\",
            r"C:\Windows\win.ini",
            r"\\server\pipe\msi-oxide-ec",
            "msi-oxide-ec",
            "\\\\.\\pipe\\a\0b",
        ] {
            assert!(
                matches!(
                    validate_pipe_name(bad),
                    Err(ClientError::InvalidPipeName(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn friendly_error_messages() {
        let nr = ClientError::NotRunning(msi_ec_protocol::PIPE_NAME.into()).to_string();
        assert!(nr.contains(r"\\.\pipe\msi-oxide-ec"), "{nr}");
        assert!(nr.contains("msi-ec-daemon"), "{nr}");
        assert!(nr.contains("not running"), "{nr}");
        let ad = ClientError::AccessDenied("p".into()).to_string();
        assert!(ad.to_lowercase().contains("access denied"), "{ad}");
        let busy = ClientError::Busy("p".into(), Duration::from_secs(2)).to_string();
        assert!(busy.contains("2.0s"), "{busy}");
        assert_eq!(
            ClientError::NotRunning(String::new()).code(),
            "daemon_not_running"
        );
    }

    #[cfg(windows)]
    #[test]
    fn connect_to_missing_pipe_is_not_running() {
        let name = format!(
            r"\\.\pipe\msi-oxide-ec-cli-unit-missing-{}",
            std::process::id()
        );
        let e = connect(&name, Duration::from_millis(100)).unwrap_err();
        assert!(
            matches!(e, ClientError::NotRunning(ref p) if *p == name),
            "{e:?}"
        );
    }
}
