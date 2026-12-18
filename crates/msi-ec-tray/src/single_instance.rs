//! Single-instance guards for `msi-ec-tray` (tray host & dashboard window).
//!
//! Each role owns a named mutex and waits on two auto-reset events:
//!
//! * `Local\msi-oxide-ec-tray` (`-show`, `-quit`): the resident Win32 tray host.
//! * `Local\msi-oxide-ec-dashboard` (`-show`, `-quit`): the on-demand egui
//!   dashboard window child process.
//!
//! Explorer restarts (`TaskbarCreated`) are handled natively by `tray-icon`.

pub enum InstanceGuard {
    /// This process is the only instance for its role; keep alive until exit.
    Primary(PrimaryGuard),
    /// Another instance is already running; this process should exit.
    Secondary,
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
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
    use windows::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

    use super::InstanceGuard;

    #[derive(Clone, Copy)]
    struct TargetNames {
        mutex: PCWSTR,
        show: PCWSTR,
        quit: PCWSTR,
        label: &'static str,
    }

    const TRAY_NAMES: TargetNames = TargetNames {
        mutex: w!("Local\\msi-oxide-ec-tray"),
        show: w!("Local\\msi-oxide-ec-tray-show"),
        quit: w!("Local\\msi-oxide-ec-tray-quit"),
        label: "msi-ec-tray",
    };

    const DASHBOARD_NAMES: TargetNames = TargetNames {
        mutex: w!("Local\\msi-oxide-ec-dashboard"),
        show: w!("Local\\msi-oxide-ec-dashboard-show"),
        quit: w!("Local\\msi-oxide-ec-dashboard-quit"),
        label: "msi-ec-tray dashboard",
    };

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
        /// Spawns a thread that invokes `on_show` whenever another process
        /// signals the show event, and `on_quit` when quit is signalled.
        pub fn spawn_listener(
            &mut self,
            on_show: impl Fn() + Send + 'static,
            on_quit: impl Fn() + Send + 'static,
        ) {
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
                        Some(Signal::Show) => on_show(),
                        Some(Signal::Quit) => {
                            tracing::info!("quit requested by another process");
                            on_quit();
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

    fn acquire_named(names: TargetNames, signal_existing: bool) -> InstanceGuard {
        // SAFETY: plain Win32 call with a static NUL-terminated name.
        let mutex = unsafe { CreateMutexW(None, false, names.mutex) };
        // Must be read immediately after CreateMutexW.
        // SAFETY: thread-local last-error read.
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

        let mutex = match mutex {
            Ok(h) => OwnedHandle(h),
            Err(e) => {
                // Fail open: better two instances than none.
                tracing::warn!("{} mutex unavailable ({e}); continuing", names.label);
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
        let show_event = create_event(names.show, "show");

        if already_exists {
            if signal_existing {
                if let Some(ev) = &show_event {
                    // SAFETY: valid event handle owned by `ev`.
                    unsafe {
                        let _ = AllowSetForegroundWindow(ASFW_ANY);
                        let _ = SetEvent(ev.0);
                    }
                }
            }
            tracing::info!("{} is already running; exiting", names.label);
            return InstanceGuard::Secondary;
        }

        let quit_event = create_event(names.quit, "quit");

        InstanceGuard::Primary(PrimaryGuard {
            _mutex: mutex,
            show_event: show_event.map(Arc::new),
            quit_event: quit_event.map(Arc::new),
            exit: Arc::new(AtomicBool::new(false)),
            listener: None,
        })
    }

    pub fn acquire(signal_existing: bool) -> InstanceGuard {
        acquire_named(TRAY_NAMES, signal_existing)
    }

    pub fn acquire_dashboard(signal_existing: bool) -> InstanceGuard {
        acquire_named(DASHBOARD_NAMES, signal_existing)
    }

    /// Signals a running dashboard child process to come to the foreground.
    pub fn signal_dashboard_show() -> bool {
        // SAFETY: plain Win32 call with a static NUL-terminated name.
        let ev = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, DASHBOARD_NAMES.show) } {
            Ok(h) => OwnedHandle(h),
            Err(_) => return false,
        };
        // SAFETY: valid event handle owned by `ev`.
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            SetEvent(ev.0).is_ok()
        }
    }

    fn request_named_quit(names: TargetNames) -> bool {
        // SAFETY: plain Win32 call with a static NUL-terminated name.
        let ev = match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, names.quit) } {
            Ok(h) => OwnedHandle(h),
            Err(_) => return false,
        };
        // SAFETY: valid event handle owned by `ev`.
        if let Err(e) = unsafe { SetEvent(ev.0) } {
            tracing::warn!("failed to signal running {} to quit: {e}", names.label);
            return false;
        }
        drop(ev);

        let deadline = Instant::now() + QUIT_WAIT;
        loop {
            // The named mutex disappears once the primary closes its handle.
            // SAFETY: plain Win32 call with a static NUL-terminated name.
            match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, names.mutex) } {
                Ok(h) => drop(OwnedHandle(h)),
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                tracing::warn!("running {} did not exit within {QUIT_WAIT:?}", names.label);
                break;
            }
            std::thread::sleep(QUIT_POLL);
        }
        true
    }

    pub fn request_quit() -> bool {
        request_named_quit(TRAY_NAMES)
    }

    pub fn request_dashboard_quit() -> bool {
        request_named_quit(DASHBOARD_NAMES)
    }
}

#[cfg(not(windows))]
mod imp {
    use super::InstanceGuard;

    pub struct PrimaryGuard;

    impl PrimaryGuard {
        pub fn spawn_listener(
            &mut self,
            _on_show: impl Fn() + Send + 'static,
            _on_quit: impl Fn() + Send + 'static,
        ) {
        }
        pub fn signal_exit(&mut self) {}
    }

    pub fn acquire(_signal_existing: bool) -> InstanceGuard {
        InstanceGuard::Primary(PrimaryGuard)
    }

    pub fn acquire_dashboard(_signal_existing: bool) -> InstanceGuard {
        InstanceGuard::Primary(PrimaryGuard)
    }

    pub fn signal_dashboard_show() -> bool {
        false
    }

    pub fn request_quit() -> bool {
        false
    }

    pub fn request_dashboard_quit() -> bool {
        false
    }
}

pub use imp::{
    acquire, acquire_dashboard, request_dashboard_quit, request_quit, signal_dashboard_show,
    PrimaryGuard,
};
