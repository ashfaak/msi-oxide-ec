//! Single-instance guard for `msi-ec-tray`.
//!
//! The first instance owns the named mutex `Local\msi-oxide-ec-tray` and
//! waits on two auto-reset events:
//!
//! * `Local\msi-oxide-ec-tray-show`: a second launch finds the mutex already
//!   present, optionally signals this event so the running instance brings
//!   its dashboard to the front, and exits.
//! * `Local\msi-oxide-ec-tray-quit`: `msi-ec-tray --quit` (e.g. from the
//!   installer / uninstaller) signals this event so the running instance
//!   shuts down exactly like the tray menu's *Quit*.
//!
//! Explorer restarts (`TaskbarCreated`) are handled natively by `tray-icon`.

use std::sync::{Arc, Mutex};

use crate::ui::SharedState;

/// Result of [`acquire`].
pub enum InstanceGuard {
    /// This process is the only tray instance; keep the guard alive until exit.
    Primary(PrimaryGuard),
    /// Another tray instance is already running; this process should exit.
    Secondary,
}

/// Shows the dashboard from a non-UI thread (same path as a tray click).
#[cfg_attr(not(windows), allow(dead_code))]
fn show_dashboard(shared: &Arc<Mutex<SharedState>>) {
    let (hwnd, egui_ctx) = {
        let mut g = shared.lock().unwrap();
        if g.quitting {
            return;
        }
        g.window_visible = true;
        (g.hwnd, g.egui_ctx.clone())
    };
    crate::ui::win32_show_window(hwnd);
    if let Some(ctx) = egui_ctx {
        ctx.request_repaint();
    }
}

/// Quits the app from a non-UI thread (same path as the tray menu's *Quit*).
#[cfg_attr(not(windows), allow(dead_code))]
fn quit_app(shared: &Arc<Mutex<SharedState>>) {
    let (hwnd, egui_ctx) = {
        let mut g = shared.lock().unwrap();
        g.quitting = true;
        (g.hwnd, g.egui_ctx.clone())
    };
    crate::ui::win32_show_window(hwnd);
    crate::ui::win32_close_window(hwnd);
    if let Some(ctx) = egui_ctx {
        ctx.request_repaint();
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, OpenMutexW, SetEvent, WaitForMultipleObjects,
        EVENT_MODIFY_STATE, INFINITE, SYNCHRONIZATION_SYNCHRONIZE,
    };

    use super::{quit_app, show_dashboard, InstanceGuard};
    use crate::ui::SharedState;

    const MUTEX_NAME: PCWSTR = w!("Local\\msi-oxide-ec-tray");
    const SHOW_EVENT_NAME: PCWSTR = w!("Local\\msi-oxide-ec-tray-show");
    const QUIT_EVENT_NAME: PCWSTR = w!("Local\\msi-oxide-ec-tray-quit");

    /// How long [`request_quit`] waits for the primary to release its mutex.
    const QUIT_WAIT: Duration = Duration::from_millis(1500);
    const QUIT_POLL: Duration = Duration::from_millis(50);

    /// Owned kernel handle, closed on drop. Kernel object handles may be used
    /// from any thread.
    struct OwnedHandle(HANDLE);

    // SAFETY: Win32 mutex/event handles are process-wide and thread-agnostic.
    unsafe impl Send for OwnedHandle {}
    // SAFETY: `SetEvent` / `WaitForMultipleObjects` are thread-safe on a shared handle.
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: we own this handle and close it exactly once.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// What a signalled handle in the listener's wait set means.
    #[derive(Clone, Copy)]
    enum Signal {
        Show,
        Quit,
    }

    pub struct PrimaryGuard {
        _mutex: OwnedHandle,
        show_event: Option<Arc<OwnedHandle>>,
        quit_event: Option<Arc<OwnedHandle>>,
        exit: Arc<AtomicBool>,
        listener: Option<JoinHandle<()>>,
    }

    impl PrimaryGuard {
        /// Spawns a thread that shows the dashboard whenever a second launch
        /// signals the show event, and quits the app when `--quit` signals
        /// the quit event. No-op if neither event could be created.
        pub fn spawn_show_listener(&mut self, shared: Arc<Mutex<SharedState>>) {
            if self.listener.is_some() {
                return;
            }
            let waits: Vec<(Signal, Arc<OwnedHandle>)> = [
                (Signal::Show, self.show_event.clone()),
                (Signal::Quit, self.quit_event.clone()),
            ]
            .into_iter()
            .filter_map(|(sig, h)| h.map(|h| (sig, h)))
            .collect();
            if waits.is_empty() {
                return;
            }
            let exit = Arc::clone(&self.exit);
            self.listener = Some(std::thread::spawn(move || {
                // `waits` keeps every handle open for the thread's lifetime.
                let handles: Vec<HANDLE> = waits.iter().map(|(_, h)| h.0).collect();
                loop {
                    // SAFETY: all handles are valid event handles kept alive by `waits`.
                    let r = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                    if exit.load(Ordering::Acquire) {
                        break;
                    }
                    let idx = r.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
                    match waits.get(idx).map(|(sig, _)| *sig) {
                        Some(Signal::Show) => show_dashboard(&shared),
                        Some(Signal::Quit) => {
                            tracing::info!("quit requested by another msi-ec-tray process");
                            quit_app(&shared);
                            break;
                        }
                        None => {
                            // WAIT_FAILED / WAIT_ABANDONED: don't spin.
                            tracing::warn!(
                                "single-instance wait failed ({:#x}); stopping listener",
                                r.0
                            );
                            break;
                        }
                    }
                }
            }));
        }

        /// Wakes the listener thread so it exits, and joins it. Idempotent.
        pub fn signal_exit(&mut self) {
            self.exit.store(true, Ordering::Release);
            // Either event wakes the listener; prefer the quit event.
            if let Some(ev) = self.quit_event.as_ref().or(self.show_event.as_ref()) {
                // SAFETY: valid event handle owned by this guard.
                unsafe {
                    let _ = SetEvent(ev.0);
                }
            }
            if let Some(h) = self.listener.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for PrimaryGuard {
        fn drop(&mut self) {
            self.signal_exit();
        }
    }

    /// Creates (or opens) an auto-reset, initially non-signalled named event.
    fn create_event(name: PCWSTR, what: &str) -> Option<OwnedHandle> {
        // SAFETY: plain Win32 call with a static NUL-terminated name.
        unsafe { CreateEventW(None, false, false, name) }
            .map(OwnedHandle)
            .map_err(|e| tracing::warn!("single-instance {what} event unavailable ({e})"))
            .ok()
    }

    pub fn acquire(signal_existing: bool) -> InstanceGuard {
        // SAFETY: plain Win32 call with a static NUL-terminated name.
        let mutex = unsafe { CreateMutexW(None, false, MUTEX_NAME) };
        // Must be read immediately after CreateMutexW.
        // SAFETY: thread-local last-error read.
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

        let mutex = match mutex {
            Ok(h) => OwnedHandle(h),
            Err(e) => {
                // Fail open: better two trays than none.
                tracing::warn!("single-instance mutex unavailable ({e}); continuing");
                return InstanceGuard::Primary(PrimaryGuard {
                    _mutex: OwnedHandle(HANDLE::default()),
                    show_event: None,
                    quit_event: None,
                    exit: Arc::new(AtomicBool::new(false)),
                    listener: None,
                });
            }
        };

        // Opens the existing event if the primary instance already created it.
        let show_event = create_event(SHOW_EVENT_NAME, "show");

        if already_exists {
            if signal_existing {
                if let Some(ev) = &show_event {
                    // SAFETY: valid event handle owned by `ev`.
                    unsafe {
                        let _ = SetEvent(ev.0);
                    }
                }
            }
            tracing::info!("msi-ec-tray is already running; exiting");
            return InstanceGuard::Secondary;
        }

        let quit_event = create_event(QUIT_EVENT_NAME, "quit");

        InstanceGuard::Primary(PrimaryGuard {
            _mutex: mutex,
            show_event: show_event.map(Arc::new),
            quit_event: quit_event.map(Arc::new),
            exit: Arc::new(AtomicBool::new(false)),
            listener: None,
        })
    }

    /// Asks a running tray instance to quit. Returns `false` when no instance
    /// is running (the quit event does not exist). Otherwise signals it and
    /// waits up to 1.5 s for the primary to release its mutex, returning `true`.
    pub fn request_quit() -> bool {
        // SAFETY: plain Win32 call with a static NUL-terminated name.
        let ev = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, QUIT_EVENT_NAME) } {
            Ok(h) => OwnedHandle(h),
            Err(_) => return false,
        };
        // SAFETY: valid event handle owned by `ev`.
        if let Err(e) = unsafe { SetEvent(ev.0) } {
            tracing::warn!("failed to signal running msi-ec-tray to quit: {e}");
            return false;
        }
        drop(ev);

        let deadline = Instant::now() + QUIT_WAIT;
        loop {
            // The named mutex disappears once the primary closes its handle.
            // SAFETY: plain Win32 call with a static NUL-terminated name.
            match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, MUTEX_NAME) } {
                Ok(h) => drop(OwnedHandle(h)),
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                tracing::warn!("running msi-ec-tray did not exit within {QUIT_WAIT:?}");
                break;
            }
            std::thread::sleep(QUIT_POLL);
        }
        true
    }
}

#[cfg(not(windows))]
mod imp {
    use std::sync::{Arc, Mutex};

    use super::InstanceGuard;
    use crate::ui::SharedState;

    pub struct PrimaryGuard;

    impl PrimaryGuard {
        pub fn spawn_show_listener(&mut self, _shared: Arc<Mutex<SharedState>>) {}
        pub fn signal_exit(&mut self) {}
    }

    pub fn acquire(_signal_existing: bool) -> InstanceGuard {
        InstanceGuard::Primary(PrimaryGuard)
    }

    pub fn request_quit() -> bool {
        false
    }
}

pub use imp::{acquire, request_quit, PrimaryGuard};
