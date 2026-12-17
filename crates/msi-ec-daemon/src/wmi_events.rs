//! `ROOT\WMI` → `MSI_Event` subscription (hardware hotkeys: Fn+F-keys,
//! Cooler Boost button, keyboard backlight, Win/Fn swap, ...).
//!
//! A dedicated MTA thread runs a semisynchronous
//! `ExecNotificationQuery("SELECT * FROM MSI_Event")` and polls
//! `IEnumWbemClassObject::Next` with a 1 s timeout, checking an
//! [`AtomicBool`] between polls so [`MsiEventWatcher::stop`] returns within
//! about a second. Every event invokes the supplied callback (the runtime
//! wires it to `DaemonRuntime::notify_hardware_hotkey_event`).
//!
//! The subscription is best-effort: if the class is missing (non-MSI
//! firmware, driver-less WMI provider) or COM fails, the watcher logs at
//! `info` and exits. Daemon startup never depends on it.
//!
//! Also hosts the small COM/WMI helpers shared with [`crate::smbios`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use tracing::{debug, info, warn};
use windows::core::BSTR;
use windows::Win32::System::Wmi::{
    IEnumWbemClassObject, IWbemClassObject, WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
    WBEM_S_TIMEDOUT,
};

/// WQL subscription for MSI hotkey / hardware events.
pub const MSI_EVENT_QUERY: &str = "SELECT * FROM MSI_Event";
/// `Next` timeout: bounds shutdown latency.
const POLL_TIMEOUT_MS: i32 = 1_000;

/// Callback invoked once per `MSI_Event`.
pub type EventCallback = Arc<dyn Fn() + Send + Sync>;

/// Background `MSI_Event` subscriber; stops (and joins) on drop.
pub struct MsiEventWatcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for MsiEventWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MsiEventWatcher")
            .field("running", &self.thread.is_some())
            .finish()
    }
}

impl MsiEventWatcher {
    /// Spawns the watcher thread. Returns `None` (after logging) only if the
    /// thread itself cannot be created; subscription failures are handled
    /// on the thread.
    pub fn start(on_event: EventCallback) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&stop);
        match thread::Builder::new()
            .name("msi-event".into())
            .spawn(move || run(&s, &on_event))
        {
            Ok(t) => Some(Self {
                stop,
                thread: Some(t),
            }),
            Err(e) => {
                warn!("could not start MSI_Event watcher thread: {e}; hardware hotkeys are not tracked");
                None
            }
        }
    }

    /// Signals the thread and joins it (at most one poll interval).
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let started = Instant::now();
            if t.join().is_err() {
                warn!("MSI_Event watcher panicked");
            }
            debug!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "MSI_Event watcher stopped"
            );
        }
    }
}

impl Drop for MsiEventWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(stop: &AtomicBool, on_event: &EventCallback) {
    let _com = match com::init_mta() {
        Ok(c) => c,
        Err(e) => {
            info!("MSI_Event: COM initialisation failed ({e}); hardware hotkeys are not tracked");
            return;
        }
    };
    let en = match subscribe() {
        Ok(en) => en,
        Err(e) => {
            info!("MSI_Event subscription unavailable ({e}); hardware hotkeys are not tracked");
            return;
        }
    };
    info!("subscribed to ROOT\\WMI MSI_Event (hardware hotkeys)");
    while !stop.load(Ordering::SeqCst) {
        let mut objs: [Option<IWbemClassObject>; 1] = [None];
        let mut returned = 0u32;
        // SAFETY: one output slot and a valid count pointer.
        let hr = unsafe { en.Next(POLL_TIMEOUT_MS, &mut objs, &mut returned) };
        if hr.0 == WBEM_S_TIMEDOUT.0 {
            continue;
        }
        if hr.is_err() {
            info!(
                "MSI_Event subscription ended ({}); hardware hotkeys are no longer tracked",
                hr.message()
            );
            break;
        }
        if returned > 0 && objs[0].take().is_some() && !stop.load(Ordering::SeqCst) {
            debug!("MSI_Event received");
            on_event();
        }
    }
    // `en` is released before `_com` uninitialises COM (reverse drop order).
    drop(en);
}

fn subscribe() -> windows::core::Result<IEnumWbemClassObject> {
    let svc = com::connect(r"ROOT\WMI")?;
    // SAFETY: valid BSTR arguments on an initialised MTA.
    let en = unsafe {
        svc.ExecNotificationQuery(
            &BSTR::from("WQL"),
            &BSTR::from(MSI_EVENT_QUERY),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        )
    }?;
    com::blanket(&en)?;
    Ok(en)
}

/// Minimal COM / WMI plumbing for daemon-side queries.
pub(crate) mod com {
    use windows::core::BSTR;
    use windows::Win32::Foundation::RPC_E_TOO_LATE;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize,
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
        RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
    };
    use windows::Win32::System::Variant::{VariantClear, VARIANT, VT_BSTR};
    use windows::Win32::System::Wmi::{IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator};

    const RPC_C_AUTHN_WINNT: u32 = 10;
    const RPC_C_AUTHZ_NONE: u32 = 0;

    /// `CoUninitialize` on drop; create only via [`init_mta`].
    pub(crate) struct Com(());

    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: paired with a successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }

    /// Joins the MTA on this thread and sets default process security
    /// (`RPC_E_TOO_LATE` when already set elsewhere is fine).
    pub(crate) fn init_mta() -> windows::core::Result<Com> {
        // SAFETY: plain COM initialisation on the calling thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        let com = Com(());
        // SAFETY: all-default process security.
        match unsafe {
            CoInitializeSecurity(
                None,
                -1,
                None,
                None,
                RPC_C_AUTHN_LEVEL_DEFAULT,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
                None,
            )
        } {
            Ok(()) => {}
            Err(e) if e.code() == RPC_E_TOO_LATE => {}
            Err(e) => tracing::debug!("CoInitializeSecurity: {e}"),
        }
        Ok(com)
    }

    pub(crate) fn blanket<T>(proxy: &T) -> windows::core::Result<()>
    where
        for<'a> &'a T: windows::core::Param<windows::core::IUnknown>,
    {
        // SAFETY: live proxy on this apartment.
        unsafe {
            CoSetProxyBlanket(
                proxy,
                RPC_C_AUTHN_WINNT,
                RPC_C_AUTHZ_NONE,
                windows::core::PCWSTR::null(),
                RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
                None,
                EOAC_NONE,
            )
        }
    }

    pub(crate) fn connect(namespace: &str) -> windows::core::Result<IWbemServices> {
        // SAFETY: COM initialised on this thread.
        let locator: IWbemLocator =
            unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }?;
        let empty = BSTR::new();
        // SAFETY: valid BSTR arguments.
        let svc = unsafe {
            locator.ConnectServer(
                &BSTR::from(namespace),
                &empty,
                &empty,
                &empty,
                0,
                &empty,
                None,
            )
        }?;
        blanket(&svc)?;
        Ok(svc)
    }

    /// Reads a string property; `None` if missing, NULL or not a BSTR.
    pub(crate) fn get_string(obj: &IWbemClassObject, name: &str) -> Option<String> {
        struct Var(VARIANT);
        impl Drop for Var {
            fn drop(&mut self) {
                // SAFETY: owned VARIANT.
                let _ = unsafe { VariantClear(&mut self.0) };
            }
        }
        let mut v = Var(VARIANT::default());
        let wide = windows::core::HSTRING::from(name);
        // SAFETY: valid name and out-VARIANT.
        unsafe {
            obj.Get(
                windows::core::PCWSTR(wide.as_ptr()),
                0,
                &mut v.0,
                None,
                None,
            )
        }
        .ok()?;
        // SAFETY: discriminant checked before reading the union member.
        unsafe {
            let inner = &v.0.Anonymous.Anonymous;
            (inner.vt == VT_BSTR).then(|| inner.Anonymous.bstrVal.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    #[test]
    fn watcher_degrades_gracefully_and_stops_quickly() {
        // On machines without MSI_Event the thread exits on its own; on MSI
        // machines it is subscribed and must stop within ~1 poll interval.
        let hits = Arc::new(AtomicUsize::new(0));
        let h = Arc::clone(&hits);
        let mut w = MsiEventWatcher::start(Arc::new(move || {
            h.fetch_add(1, Ordering::SeqCst);
        }))
        .expect("thread spawns");
        thread::sleep(Duration::from_millis(200));
        let t = Instant::now();
        w.stop();
        assert!(
            t.elapsed() < Duration::from_millis(1_800),
            "stop took {:?}",
            t.elapsed()
        );
        w.stop(); // idempotent
    }
}
