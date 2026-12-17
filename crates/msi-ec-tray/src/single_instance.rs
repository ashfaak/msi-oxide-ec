//! Single-instance guard for `msi-ec-tray`.
//!
//! The first instance owns the named mutex `Local\msi-oxide-ec-tray` and
//! waits on the auto-reset event `Local\msi-oxide-ec-tray-show`. A second
//! launch finds the mutex already present, optionally signals the event so the
//! running instance brings its dashboard to the front, and exits.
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

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use windows::core::w;
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject, INFINITE,
    };

    use super::{show_dashboard, InstanceGuard};
    use crate::ui::SharedState;

    /// Owned kernel handle, closed on drop. Kernel object handles may be used
    /// from any thread.
    struct OwnedHandle(HANDLE);

    // SAFETY: Win32 mutex/event handles are process-wide and thread-agnostic.
    unsafe impl Send for OwnedHandle {}
    // SAFETY: `SetEvent` / `WaitForSingleObject` are thread-safe on a shared handle.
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

    pub struct PrimaryGuard {
        _mutex: OwnedHandle,
        event: Option<Arc<OwnedHandle>>,
        exit: Arc<AtomicBool>,
        listener: Option<JoinHandle<()>>,
    }

    impl PrimaryGuard {
        /// Spawns a thread that shows the dashboard whenever a second launch
        /// signals the show event. No-op if the event could not be created.
        pub fn spawn_show_listener(&mut self, shared: Arc<Mutex<SharedState>>) {
            if self.listener.is_some() {
                return;
            }
            let Some(event) = self.event.clone() else {
                return;
            };
            let exit = Arc::clone(&self.exit);
            self.listener = Some(std::thread::spawn(move || loop {
                // SAFETY: `event` keeps the handle open for the thread's lifetime.
                let _ = unsafe { WaitForSingleObject(event.0, INFINITE) };
                if exit.load(Ordering::Acquire) {
                    break;
                }
                show_dashboard(&shared);
            }));
        }

        /// Wakes the listener thread so it exits, and joins it. Idempotent.
        pub fn signal_exit(&mut self) {
            self.exit.store(true, Ordering::Release);
            if let Some(event) = &self.event {
                // SAFETY: valid event handle owned by this guard.
                unsafe {
                    let _ = SetEvent(event.0);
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

    pub fn acquire(signal_existing: bool) -> InstanceGuard {
        // SAFETY: plain Win32 call with a static NUL-terminated name.
        let mutex = unsafe { CreateMutexW(None, false, w!("Local\\msi-oxide-ec-tray")) };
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
                    event: None,
                    exit: Arc::new(AtomicBool::new(false)),
                    listener: None,
                });
            }
        };

        // Auto-reset, initially non-signalled. Opens the existing event if
        // the primary instance already created it.
        // SAFETY: plain Win32 call with a static NUL-terminated name.
        let event =
            unsafe { CreateEventW(None, false, false, w!("Local\\msi-oxide-ec-tray-show")) }
                .map(OwnedHandle)
                .map_err(|e| tracing::warn!("single-instance show event unavailable ({e})"))
                .ok();

        if already_exists {
            if signal_existing {
                if let Some(ev) = &event {
                    // SAFETY: valid event handle owned by `ev`.
                    unsafe {
                        let _ = SetEvent(ev.0);
                    }
                }
            }
            tracing::info!("msi-ec-tray is already running; exiting");
            return InstanceGuard::Secondary;
        }

        InstanceGuard::Primary(PrimaryGuard {
            _mutex: mutex,
            event: event.map(Arc::new),
            exit: Arc::new(AtomicBool::new(false)),
            listener: None,
        })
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
}

pub use imp::{acquire, PrimaryGuard};
