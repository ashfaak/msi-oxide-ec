//! Zero-admin Win32 Named Pipe server (no async runtime).
//!
//! * Explicit DACL ([`PIPE_SDDL`]): SYSTEM and Administrators get full
//!   control, as does the pipe's owner (so a non-elevated `--console` daemon
//!   can still create further instances); interactive and authenticated
//!   users get `GENERIC_READ` +
//!   `FILE_WRITE_DATA` only (no `FILE_CREATE_PIPE_INSTANCE`), so the CLI works
//!   without elevation but cannot squat the pipe name.
//! * `PIPE_REJECT_REMOTE_CLIENTS`: the pipe is local-only.
//! * The first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so
//!   startup fails loudly if another process already owns the name.
//! * All I/O is overlapped and every wait also watches one manual-reset
//!   shutdown event, so [`PipeServer::shutdown`] cancels a pending
//!   `ConnectNamedPipe` / `ReadFile` / `WriteFile` immediately instead of
//!   hanging until a client shows up.
//!
//! Framing is newline-delimited JSON (see `msi_ec_protocol`). Each complete
//! line is decoded into a [`Request`], passed to the handler, and answered
//! with exactly one [`Response`] line. Lines longer than
//! [`MAX_LINE_BYTES`] get a `line_too_long` error and the connection closes.
//! Each client is served on its own thread, so clients run concurrently.

use std::io;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use msi_ec_protocol::{decode_line, encode_line, error_codes, Request, Response, MAX_LINE_BYTES};
use tracing::{debug, info, warn};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, HANDLE, HLOCAL,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, GetTokenInformation, RevertToSelf, TokenElevation,
    WinBuiltinAdministratorsSid, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
    SECURITY_MAX_SID_SIZE, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, ImpersonateNamedPipeClient,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, OpenThreadToken, SetEvent, WaitForMultipleObjects, INFINITE,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// Pipe DACL: SYSTEM, Administrators and the pipe's owner (`OW`, the
/// daemon's own account) get full control; Interactive + Authenticated Users
/// get [`PIPE_CLIENT_ACCESS`] only.
///
/// Deliberately *not* `GW`: for pipes, `FILE_GENERIC_WRITE` includes
/// `FILE_APPEND_DATA`, which is `FILE_CREATE_PIPE_INSTANCE` (`0x4`). Granting
/// it would let any user create a rogue server instance of our pipe name and
/// race the daemon for clients. `FILE_WRITE_ATTRIBUTES` / `FILE_WRITE_EA` are
/// not needed either.
///
/// The `OW` ACE is what lets the daemon itself create instance #2..N while
/// earlier instances are open, when it is *not* SYSTEM/admin (`--console`
/// as a normal user, tests). Without it, a non-elevated daemon could only
/// ever serve one client at a time.
pub const PIPE_SDDL: &str =
    "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;0x0012008B;;;IU)(A;;0x0012008B;;;AU)";

/// Rights granted to non-admin clients: `FILE_GENERIC_READ` (`0x00120089` =
/// `READ_CONTROL | SYNCHRONIZE | FILE_READ_DATA | FILE_READ_EA |
/// FILE_READ_ATTRIBUTES`) plus `FILE_WRITE_DATA` (`0x2`). Exactly what a
/// client opening with `GENERIC_READ | FILE_WRITE_DATA` asks for.
pub const PIPE_CLIENT_ACCESS: u32 = 0x0012_008B;

/// `FILE_CREATE_PIPE_INSTANCE` — must never be granted to non-admins.
pub const FILE_CREATE_PIPE_INSTANCE: u32 = 0x0000_0004;

/// Per-instance kernel buffer size hint.
const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
/// Read chunk size.
const READ_CHUNK: usize = 8 * 1024;

/// Caller privilege metadata resolved from the connected pipe client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerIdentity {
    /// True iff the connected pipe client's token is elevated AND a member
    /// of `BUILTIN\Administrators`.
    pub is_elevated_admin: bool,
}

/// Request handler invoked once per request line, possibly from several
/// client threads at the same time.
pub type RequestHandler = Arc<dyn Fn(Request, PeerIdentity) -> Response + Send + Sync + 'static>;

fn peer_is_elevated_admin(pipe: HANDLE) -> bool {
    struct RevertGuard;
    impl Drop for RevertGuard {
        fn drop(&mut self) {
            // SAFETY: always paired with a successful `ImpersonateNamedPipeClient`.
            unsafe {
                let _ = RevertToSelf();
            }
        }
    }

    // SAFETY: `pipe` is a connected server Named Pipe handle.
    if unsafe { ImpersonateNamedPipeClient(pipe) }.is_err() {
        return false;
    }
    let _revert = RevertGuard;

    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentThread()` is a pseudo-handle; `token` is closed via `OwnedHandle`.
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) }.is_err() {
        return false;
    }
    let token = OwnedHandle(token);

    let mut elev = TOKEN_ELEVATION::default();
    let mut ret_len = 0u32;
    // SAFETY: `elev` is sized for `TOKEN_ELEVATION`.
    let elev_ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            Some((&mut elev as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    }
    .is_ok();
    if !elev_ok || elev.TokenIsElevated == 0 {
        return false;
    }

    let mut sid_buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut sid_len = sid_buf.len() as u32;
    // SAFETY: `sid_buf` has `SECURITY_MAX_SID_SIZE` bytes.
    if unsafe {
        CreateWellKnownSid(
            WinBuiltinAdministratorsSid,
            None,
            Some(PSID(sid_buf.as_mut_ptr().cast())),
            &mut sid_len,
        )
    }
    .is_err()
    {
        return false;
    }

    let mut is_member = windows::core::BOOL::default();
    // SAFETY: `token` is an impersonation token and `sid_buf` holds a valid SID.
    if unsafe {
        CheckTokenMembership(
            Some(token.raw()),
            PSID(sid_buf.as_mut_ptr().cast()),
            &mut is_member,
        )
    }
    .is_err()
    {
        return false;
    }
    is_member.as_bool()
}

// ---------------------------------------------------------------------------
// RAII wrappers
// ---------------------------------------------------------------------------

/// An owned kernel `HANDLE`, closed on drop.
#[derive(Debug)]
pub(crate) struct OwnedHandle(HANDLE);

// SAFETY: kernel handles are process-wide values; the Win32 calls we make on
// them (events, pipes with overlapped I/O) are thread-safe.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: we own the handle and close it exactly once.
            if let Err(e) = unsafe { CloseHandle(self.0) } {
                warn!("CloseHandle failed: {e}");
            }
        }
    }
}

/// A Win32 event object.
#[derive(Debug)]
pub(crate) struct Event(OwnedHandle);

impl Event {
    pub(crate) fn new(manual_reset: bool) -> io::Result<Self> {
        // SAFETY: plain object creation; no name, default security.
        let h =
            unsafe { CreateEventW(None, manual_reset, false, PCWSTR::null()) }.map_err(win_err)?;
        Ok(Event(OwnedHandle(h)))
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.0.raw()
    }

    pub(crate) fn set(&self) {
        // SAFETY: valid event handle.
        if let Err(e) = unsafe { SetEvent(self.raw()) } {
            warn!("SetEvent failed: {e}");
        }
    }
}

/// Self-relative security descriptor allocated by
/// `ConvertStringSecurityDescriptorToSecurityDescriptorW`; `LocalFree` on drop.
pub(crate) struct SecurityDescriptor(pub(crate) PSECURITY_DESCRIPTOR);

impl SecurityDescriptor {
    pub(crate) fn from_sddl(sddl: &str) -> io::Result<Self> {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let wide = HSTRING::from(sddl);
        // SAFETY: valid NUL-terminated string; `sd` receives a LocalAlloc'd buffer.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .map_err(win_err)?;
        Ok(SecurityDescriptor(sd))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0 .0,
            bInheritHandle: false.into(),
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { LocalFree(Some(HLOCAL(self.0 .0))) };
        }
    }
}

pub(crate) fn win_err(e: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(e.code().0 & 0xFFFF)
}

fn is_win32(e: &windows::core::Error, code: windows::Win32::Foundation::WIN32_ERROR) -> bool {
    e.code() == code.to_hresult()
}

// ---------------------------------------------------------------------------
// Overlapped helpers
// ---------------------------------------------------------------------------

/// Outcome of one overlapped operation.
enum IoOutcome {
    Done(u32),
    Shutdown,
}

/// Runs one overlapped operation on `pipe`, waiting on both its completion
/// event and `shutdown`. On shutdown the I/O is cancelled and fully drained
/// before returning, so `ov` is never freed while the kernel still uses it.
fn overlapped_io(
    pipe: HANDLE,
    shutdown: &Event,
    start: impl FnOnce(*mut OVERLAPPED) -> windows::core::Result<()>,
) -> io::Result<IoOutcome> {
    let done = Event::new(true)?;
    let mut ov = OVERLAPPED {
        hEvent: done.raw(),
        ..Default::default()
    };
    match start(&mut ov) {
        Ok(()) => {}
        Err(e) if is_win32(&e, ERROR_IO_PENDING) => {}
        Err(e) => return Err(win_err(e)),
    }
    // SAFETY: both handles are live for the duration of the wait.
    let w = unsafe { WaitForMultipleObjects(&[shutdown.raw(), done.raw()], false, INFINITE) };
    let mut n = 0u32;
    if w == WAIT_OBJECT_0 {
        // SAFETY: cancel only our own request, then wait for the kernel to
        // finish with `ov` (bWait = TRUE).
        unsafe {
            let _ = CancelIoEx(pipe, Some(&ov));
            let _ = GetOverlappedResult(pipe, &ov, &mut n, true);
        }
        return Ok(IoOutcome::Shutdown);
    }
    // SAFETY: the operation has completed (its event is signalled).
    unsafe { GetOverlappedResult(pipe, &ov, &mut n, false) }.map_err(win_err)?;
    Ok(IoOutcome::Done(n))
}

/// Writes all of `buf`; returns `false` if shutdown interrupted it.
fn write_all(pipe: HANDLE, shutdown: &Event, mut buf: &[u8]) -> io::Result<bool> {
    while !buf.is_empty() {
        // SAFETY: `buf` outlives the overlapped op (overlapped_io drains it).
        let r = overlapped_io(pipe, shutdown, |ov| unsafe {
            WriteFile(pipe, Some(buf), None, Some(ov))
        })?;
        match r {
            IoOutcome::Done(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "pipe write returned 0",
                ))
            }
            IoOutcome::Done(n) => buf = &buf[n as usize..],
            IoOutcome::Shutdown => return Ok(false),
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

/// A running Named Pipe server. Dropping it calls [`PipeServer::shutdown`].
pub struct PipeServer {
    name: String,
    shutdown: Arc<Event>,
    accept: Option<JoinHandle<()>>,
    clients: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl std::fmt::Debug for PipeServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeServer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Creates one pipe instance with the daemon's security descriptor.
fn create_instance(
    name: &HSTRING,
    sd: &SecurityDescriptor,
    first: bool,
) -> io::Result<OwnedHandle> {
    let sa = sd.attributes();
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    // SAFETY: `name` and `sa` (and the descriptor it points to) outlive the call.
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            Some(&sa),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_invalid() {
        // SAFETY: reads thread-local last-error.
        let e = unsafe { GetLastError() };
        return Err(io::Error::from_raw_os_error(e.0 as i32));
    }
    Ok(OwnedHandle(h))
}

impl PipeServer {
    /// Creates the first pipe instance (failing if the name is taken) and
    /// starts accepting clients on a background thread.
    pub fn start(pipe_name: &str, handler: RequestHandler) -> io::Result<Self> {
        let shutdown = Arc::new(Event::new(true)?);
        let clients: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<io::Result<()>>(1);

        let name = pipe_name.to_owned();
        let sd_shutdown = Arc::clone(&shutdown);
        let sd_clients = Arc::clone(&clients);
        let accept = thread::Builder::new()
            .name("pipe-accept".into())
            .spawn(move || accept_loop(name, handler, sd_shutdown, sd_clients, ready_tx))?;

        match ready_rx.recv() {
            Ok(Ok(())) => {
                info!(pipe = pipe_name, "named pipe server listening");
                Ok(Self {
                    name: pipe_name.to_owned(),
                    shutdown,
                    accept: Some(accept),
                    clients,
                })
            }
            Ok(Err(e)) => {
                let _ = accept.join();
                Err(e)
            }
            Err(_) => {
                let _ = accept.join();
                Err(io::Error::other("pipe accept thread exited during startup"))
            }
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Signals shutdown, cancels pending I/O and joins every thread.
    /// Idempotent.
    pub fn shutdown(&mut self) {
        self.shutdown.set();
        if let Some(h) = self.accept.take() {
            if h.join().is_err() {
                warn!("pipe accept thread panicked");
            }
            let handles: Vec<_> =
                std::mem::take(&mut *self.clients.lock().unwrap_or_else(|p| p.into_inner()));
            for h in handles {
                if h.join().is_err() {
                    warn!("pipe client thread panicked");
                }
            }
            info!(pipe = %self.name, "named pipe server stopped");
        }
    }
}

impl Drop for PipeServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn accept_loop(
    name: String,
    handler: RequestHandler,
    shutdown: Arc<Event>,
    clients: Arc<Mutex<Vec<JoinHandle<()>>>>,
    ready: mpsc::SyncSender<io::Result<()>>,
) {
    let wide = HSTRING::from(name.as_str());
    let sd = match SecurityDescriptor::from_sddl(PIPE_SDDL) {
        Ok(sd) => sd,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let mut next = match create_instance(&wide, &sd, true) {
        Ok(h) => Some(h),
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    drop(ready);

    let mut client_id = 0u64;
    loop {
        let pipe = match next.take() {
            Some(p) => p,
            None => match create_instance(&wide, &sd, false) {
                Ok(p) => p,
                Err(e) => {
                    warn!("CreateNamedPipeW failed: {e}; retrying");
                    // Back off but stay responsive to shutdown.
                    if wait_shutdown(&shutdown, Duration::from_millis(250)) {
                        break;
                    }
                    continue;
                }
            },
        };
        let h = pipe.raw();
        // SAFETY: `ov` is managed by overlapped_io.
        let r = overlapped_io(h, &shutdown, |ov| unsafe { ConnectNamedPipe(h, Some(ov)) });
        match r {
            Ok(IoOutcome::Shutdown) => break,
            Ok(IoOutcome::Done(_)) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_CONNECTED.0 as i32) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_NO_DATA.0 as i32) => {
                // Client connected and already left.
                // SAFETY: valid pipe handle.
                unsafe {
                    let _ = DisconnectNamedPipe(h);
                }
                continue;
            }
            Err(e) => {
                warn!("ConnectNamedPipe failed: {e}");
                if wait_shutdown(&shutdown, Duration::from_millis(50)) {
                    break;
                }
                continue;
            }
        }

        client_id += 1;
        let id = client_id;
        let handler = Arc::clone(&handler);
        let sd_shutdown = Arc::clone(&shutdown);
        let spawn = thread::Builder::new()
            .name(format!("pipe-client-{id}"))
            .spawn(move || serve_client(id, pipe, &handler, &sd_shutdown));
        let mut list = clients.lock().unwrap_or_else(|p| p.into_inner());
        list.retain(|h| !h.is_finished());
        match spawn {
            Ok(h) => list.push(h),
            Err(e) => warn!("failed to spawn pipe client thread: {e}"),
        }
    }
    debug!("pipe accept loop exiting");
}

/// Waits up to `d` for shutdown; returns `true` if shutdown was signalled.
fn wait_shutdown(shutdown: &Event, d: Duration) -> bool {
    let ms = u32::try_from(d.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: valid event handle.
    let w = unsafe { WaitForMultipleObjects(&[shutdown.raw()], false, ms) };
    w == WAIT_OBJECT_0
}

fn respond(pipe: HANDLE, shutdown: &Event, resp: &Response) -> io::Result<bool> {
    let line = encode_line(resp).unwrap_or_else(|e| {
        // Response types always serialize; keep the connection protocol-valid anyway.
        encode_line(&Response::error(error_codes::INTERNAL, e.to_string()))
            .expect("error response serializes")
    });
    write_all(pipe, shutdown, line.as_bytes())
}

/// Handles one complete line (without the `\n`). Returns `Ok(false)` to stop.
fn handle_line(
    pipe: HANDLE,
    shutdown: &Event,
    handler: &RequestHandler,
    line: &[u8],
) -> io::Result<bool> {
    if line.len() > MAX_LINE_BYTES {
        let resp = Response::error(
            error_codes::LINE_TOO_LONG,
            format!("request line exceeds {MAX_LINE_BYTES} bytes"),
        );
        respond(pipe, shutdown, &resp)?;
        return Ok(false);
    }
    let text = match std::str::from_utf8(line) {
        Ok(t) => t,
        Err(e) => {
            return respond(
                pipe,
                shutdown,
                &Response::error(error_codes::BAD_REQUEST, format!("invalid UTF-8: {e}")),
            )
        }
    };
    if text.trim().is_empty() {
        return Ok(true);
    }
    let resp = match decode_line::<Request>(text) {
        Ok(req) => {
            debug!(?req, "pipe request");
            let peer = PeerIdentity {
                is_elevated_admin: peer_is_elevated_admin(pipe),
            };
            let handler = Arc::clone(handler);
            // A panicking handler must not take the connection thread down
            // without an answer.
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || handler(req, peer)))
                .unwrap_or_else(|_| {
                    Response::error(error_codes::INTERNAL, "request handler panicked")
                })
        }
        Err(e) => Response::error(error_codes::BAD_REQUEST, e.to_string()),
    };
    respond(pipe, shutdown, &resp)
}

fn serve_client(id: u64, pipe: OwnedHandle, handler: &RequestHandler, shutdown: &Event) {
    debug!(client = id, "pipe client connected");
    let h = pipe.raw();
    let mut buf: Vec<u8> = Vec::with_capacity(READ_CHUNK);
    let mut chunk = vec![0u8; READ_CHUNK];

    let result: io::Result<()> = (|| {
        loop {
            // SAFETY: `chunk` outlives the overlapped op (overlapped_io drains it).
            let r = overlapped_io(h, shutdown, |ov| unsafe {
                ReadFile(h, Some(&mut chunk), None, Some(ov))
            });
            let n = match r {
                Ok(IoOutcome::Done(0)) => return Ok(()),
                Ok(IoOutcome::Done(n)) => n as usize,
                Ok(IoOutcome::Shutdown) => return Ok(()),
                Err(e)
                    if [
                        ERROR_BROKEN_PIPE,
                        ERROR_PIPE_NOT_CONNECTED,
                        ERROR_OPERATION_ABORTED,
                    ]
                    .iter()
                    .any(|c| e.raw_os_error() == Some(c.0 as i32)) =>
                {
                    return Ok(())
                }
                Err(e) => return Err(e),
            };
            let scan_from = buf.len();
            buf.extend_from_slice(&chunk[..n]);

            let mut start = 0usize;
            let mut search = scan_from;
            while let Some(pos) = buf[search..].iter().position(|&b| b == b'\n') {
                let end = search + pos;
                if !handle_line(h, shutdown, handler, &buf[start..end])? {
                    return Ok(());
                }
                start = end + 1;
                search = start;
            }
            buf.drain(..start);
            if buf.len() > MAX_LINE_BYTES {
                // Unterminated line already over the limit: reject and close.
                handle_line(h, shutdown, handler, &buf)?;
                return Ok(());
            }
        }
    })();

    if let Err(e) = result {
        debug!(client = id, "pipe client error: {e}");
    }
    // Plain CloseHandle (via drop), deliberately without FlushFileBuffers
    // (blocks on a client that stopped reading, defeating shutdown) or
    // DisconnectNamedPipe (discards a final unread response such as
    // `line_too_long`). The instance is never reused, so close is enough.
    drop(pipe);
    debug!(client = id, "pipe client disconnected");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::PWSTR;
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        GetAce, GetSecurityDescriptorDacl, ACCESS_ALLOWED_ACE, ACL, PSID,
    };

    /// Parses [`PIPE_SDDL`] with the real Win32 API and returns
    /// `(sid string, access mask)` for every ACE in the DACL.
    fn dacl_entries() -> Vec<(String, u32)> {
        let sd = SecurityDescriptor::from_sddl(PIPE_SDDL).expect("SDDL must be accepted by Win32");
        let mut present = windows::core::BOOL::default();
        let mut defaulted = windows::core::BOOL::default();
        let mut acl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `sd` is a valid self-relative descriptor that outlives `acl`.
        unsafe { GetSecurityDescriptorDacl(sd.0, &mut present, &mut acl, &mut defaulted) }.unwrap();
        assert!(present.as_bool() && !acl.is_null(), "DACL present");
        // SAFETY: `acl` points into `sd`.
        let count = unsafe { (*acl).AceCount };
        (0..u32::from(count))
            .map(|i| {
                let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
                // SAFETY: index < AceCount; every ACE in this SDDL is ACCESS_ALLOWED.
                unsafe {
                    GetAce(acl, i, &mut ace).unwrap();
                    let ace = &*(ace as *const ACCESS_ALLOWED_ACE);
                    let sid = PSID(&ace.SidStart as *const u32 as *mut _);
                    let mut s = PWSTR::null();
                    ConvertSidToStringSidW(sid, &mut s).unwrap();
                    let text = s.to_string().unwrap();
                    LocalFree(Some(HLOCAL(s.0 as *mut _)));
                    (text, ace.Mask)
                }
            })
            .collect()
    }

    #[test]
    fn sddl_parses_and_never_grants_create_pipe_instance_to_users() {
        let entries = dacl_entries();
        let mask = |sid: &str| {
            entries
                .iter()
                .find(|(s, _)| s == sid)
                .unwrap_or_else(|| panic!("no ACE for {sid} in {entries:?}"))
                .1
        };
        // SYSTEM, BUILTIN\Administrators and OWNER RIGHTS: GENERIC_ALL.
        assert_eq!(mask("S-1-5-18"), 0x1000_0000);
        assert_eq!(mask("S-1-5-32-544"), 0x1000_0000);
        assert_eq!(mask("S-1-3-4"), 0x1000_0000);
        // INTERACTIVE and Authenticated Users: read + FILE_WRITE_DATA only.
        for sid in ["S-1-5-4", "S-1-5-11"] {
            let m = mask(sid);
            assert_eq!(m, PIPE_CLIENT_ACCESS, "{sid}");
            assert_eq!(
                m & FILE_CREATE_PIPE_INSTANCE,
                0,
                "{sid} must not create pipe instances"
            );
            assert_ne!(m & 0x0000_0002, 0, "{sid} needs FILE_WRITE_DATA");
            // No generic bits (GENERIC_WRITE maps to include FILE_APPEND_DATA = 0x4)
            // and no WRITE_DAC / WRITE_OWNER / DELETE.
            assert_eq!(m & 0xF00D_0000, 0, "{sid}: {m:#010x}");
            // No FILE_WRITE_EA / FILE_WRITE_ATTRIBUTES.
            assert_eq!(m & 0x0000_0110, 0, "{sid}: {m:#010x}");
        }
        assert_eq!(entries.len(), 5);
    }
}
