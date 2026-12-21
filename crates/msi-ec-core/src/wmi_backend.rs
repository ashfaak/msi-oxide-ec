//! Native COM/WMI backend talking to `root\WMI` → `MSI_ACPI`.
//!
//! No PowerShell, no kernel driver: every call is an `IWbemServices::ExecMethod`
//! on the active `MSI_ACPI` instance (`Get_EC`, `Get_Data`, `Set_Data`).
//!
//! # Threading model
//!
//! COM interface pointers are apartment-bound. To keep [`MsiAcpiBackend`]
//! `Send + Sync` without any cross-apartment marshalling, a dedicated worker
//! thread owns *all* COM state for its whole lifetime:
//!
//! 1. the worker calls `CoInitializeEx(MTA)`, connects to WMI and resolves the
//!    instance path, then reports success/failure back to [`MsiAcpiBackend::connect`];
//! 2. callers send [`Op`]s over an `mpsc` channel and block on a per-call
//!    reply channel (with a timeout). A job that times out before the worker
//!    claims it is cancelled and never reaches WMI (except urgent
//!    `write_byte_uncancelled` writes, which stay queued); reads fail fast while
//!    the worker is stuck in a call past the timeout, writes still queue;
//! 3. dropping the backend closes the channel; the worker releases every COM
//!    object and then calls `CoUninitialize` on its own thread.
//!
//! # Memory safety
//!
//! `VARIANT` and `SAFEARRAY` are wrapped in RAII guards ([`Variant`],
//! [`OwnedSafeArray`], [`SafeArrayAccess`]) so every exit path, including `?`
//! early returns, runs `VariantClear` / `SafeArrayDestroy` / `SafeArrayUnaccessData`.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::core::{w, IUnknown, Interface, BSTR, PCWSTR};
use windows::Win32::Foundation::RPC_E_TOO_LATE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize,
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE, SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayCreateVector, SafeArrayDestroy, SafeArrayGetDim,
    SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Variant::{
    VariantClear, VARENUM, VARIANT, VT_ARRAY, VT_BOOL, VT_BSTR, VT_UI1, VT_UNKNOWN,
};
use windows::Win32::System::Wmi::{
    IEnumWbemClassObject, IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator,
    WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE,
};

use crate::acpi_abi::{self, PACKAGE_LEN};
use crate::backend::EcBackend;
use crate::error::{EcError, Result};

/// WMI namespace hosting the MSI ACPI bridge.
pub const WMI_NAMESPACE: &str = r"ROOT\WMI";
/// Class exposing `Get_EC` / `Get_Data` / `Set_Data`.
pub const MSI_ACPI_CLASS: &str = "MSI_ACPI";
/// Embedded-object class used as the method I/O buffer.
pub const PACKAGE_CLASS: &str = "Package_32";

/// Default per-call timeout for a WMI round-trip.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// `RPC_C_AUTHN_WINNT` / `RPC_C_AUTHZ_NONE` (avoid pulling in `Win32_System_Rpc`).
const RPC_C_AUTHN_WINNT: u32 = 10;
const RPC_C_AUTHZ_NONE: u32 = 0;
/// Timeout passed to `IEnumWbemClassObject::Next`, milliseconds.
const ENUM_TIMEOUT_MS: i32 = 10_000;

// ---------------------------------------------------------------------------
// Error helpers
// ---------------------------------------------------------------------------

fn wmi_err(context: impl Into<String>) -> impl FnOnce(windows::core::Error) -> EcError {
    let context = context.into();
    move |e| EcError::Wmi {
        context,
        hresult: e.code().0 as u32,
        message: e.message().to_string(),
    }
}

// ---------------------------------------------------------------------------
// RAII: VARIANT
// ---------------------------------------------------------------------------

/// Owned `VARIANT`; `VariantClear` on drop releases BSTRs, interfaces and arrays.
struct Variant(VARIANT);

impl Variant {
    fn empty() -> Self {
        // Zeroed == VT_EMPTY.
        Variant(VARIANT::default())
    }

    fn vt(&self) -> VARENUM {
        // SAFETY: every VARIANT (incl. zeroed) has a valid `vt` discriminant.
        unsafe { self.0.Anonymous.Anonymous.vt }
    }

    fn as_mut_ptr(&mut self) -> *mut VARIANT {
        &mut self.0
    }

    fn as_ptr(&self) -> *const VARIANT {
        &self.0
    }

    /// Takes ownership of an interface pointer as `VT_UNKNOWN`.
    fn from_unknown(unk: IUnknown) -> Self {
        let mut v = VARIANT::default();
        // SAFETY: we set the discriminant and the matching union member; the
        // reference we move in is released by VariantClear in Drop.
        unsafe {
            let inner = &mut *v.Anonymous.Anonymous;
            inner.vt = VT_UNKNOWN;
            inner.Anonymous.punkVal = ManuallyDrop::new(Some(unk));
        }
        Variant(v)
    }

    /// Takes ownership of a `VT_UI1` SAFEARRAY as `VT_ARRAY | VT_UI1`.
    fn from_u8_array(arr: OwnedSafeArray) -> Self {
        let mut v = VARIANT::default();
        // SAFETY: as above; VariantClear will SafeArrayDestroy the array.
        unsafe {
            let inner = &mut *v.Anonymous.Anonymous;
            inner.vt = VARENUM(VT_ARRAY.0 | VT_UI1.0);
            inner.Anonymous.parray = arr.into_raw();
        }
        Variant(v)
    }

    fn as_bool(&self) -> Option<bool> {
        if self.vt() == VT_BOOL {
            // SAFETY: discriminant checked.
            Some(unsafe { self.0.Anonymous.Anonymous.Anonymous.boolVal }.as_bool())
        } else {
            None
        }
    }

    fn as_string(&self) -> Option<String> {
        if self.vt() == VT_BSTR {
            // SAFETY: discriminant checked; we only borrow the BSTR.
            let b: &BSTR = unsafe { &self.0.Anonymous.Anonymous.Anonymous.bstrVal };
            Some(b.to_string())
        } else {
            None
        }
    }

    /// Returns a new reference to the contained interface (`VT_UNKNOWN`).
    fn to_unknown(&self) -> Option<IUnknown> {
        if self.vt() == VT_UNKNOWN {
            // SAFETY: discriminant checked; cloning AddRefs, the original
            // reference stays owned by this VARIANT.
            let p: &Option<IUnknown> = unsafe { &self.0.Anonymous.Anonymous.Anonymous.punkVal };
            p.clone()
        } else {
            None
        }
    }

    /// Copies out a `VT_ARRAY | VT_UI1` payload.
    fn to_u8_vec(&self) -> Result<Vec<u8>> {
        if self.vt() != VARENUM(VT_ARRAY.0 | VT_UI1.0) {
            return Err(EcError::Backend(format!(
                "expected VT_ARRAY|VT_UI1, got vt=0x{:04X}",
                self.vt().0
            )));
        }
        // SAFETY: discriminant checked; the array remains owned by the VARIANT.
        let psa = unsafe { self.0.Anonymous.Anonymous.Anonymous.parray };
        // SAFETY: psa came from a live VARIANT of type VT_ARRAY|VT_UI1.
        unsafe { read_u8_safearray(psa) }
    }
}

impl Drop for Variant {
    fn drop(&mut self) {
        // SAFETY: self.0 is a valid, owned VARIANT.
        if let Err(e) = unsafe { VariantClear(&mut self.0) } {
            warn!("VariantClear failed: {e}");
        }
    }
}

// ---------------------------------------------------------------------------
// RAII: SAFEARRAY
// ---------------------------------------------------------------------------

/// Owned SAFEARRAY; `SafeArrayDestroy` on drop unless handed to a [`Variant`].
struct OwnedSafeArray(*mut SAFEARRAY);

impl OwnedSafeArray {
    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let len = u32::try_from(bytes.len())
            .map_err(|_| EcError::Backend("SAFEARRAY too large".into()))?;
        // SAFETY: plain allocation call.
        let psa = unsafe { SafeArrayCreateVector(VT_UI1, 0, len) };
        if psa.is_null() {
            return Err(EcError::Backend(
                "SafeArrayCreateVector returned NULL".into(),
            ));
        }
        let arr = OwnedSafeArray(psa);
        if !bytes.is_empty() {
            // SAFETY: psa is a valid 1-D VT_UI1 array of `len` elements.
            let access = unsafe { SafeArrayAccess::new(psa)? };
            // SAFETY: the locked data region is exactly `len` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), access.data, bytes.len());
            }
        }
        Ok(arr)
    }

    fn into_raw(self) -> *mut SAFEARRAY {
        let p = self.0;
        std::mem::forget(self);
        p
    }
}

impl Drop for OwnedSafeArray {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: we own the array.
            if let Err(e) = unsafe { SafeArrayDestroy(self.0) } {
                warn!("SafeArrayDestroy failed: {e}");
            }
        }
    }
}

/// Lock guard for `SafeArrayAccessData` / `SafeArrayUnaccessData`.
struct SafeArrayAccess {
    psa: *mut SAFEARRAY,
    data: *mut u8,
}

impl SafeArrayAccess {
    /// # Safety
    /// `psa` must be a valid SAFEARRAY that outlives the guard.
    unsafe fn new(psa: *mut SAFEARRAY) -> Result<Self> {
        let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
        unsafe { SafeArrayAccessData(psa, &mut data) }.map_err(wmi_err("SafeArrayAccessData"))?;
        Ok(Self {
            psa,
            data: data.cast(),
        })
    }
}

impl Drop for SafeArrayAccess {
    fn drop(&mut self) {
        // SAFETY: paired with the successful SafeArrayAccessData in `new`.
        if let Err(e) = unsafe { SafeArrayUnaccessData(self.psa) } {
            warn!("SafeArrayUnaccessData failed: {e}");
        }
    }
}

/// # Safety
/// `psa` must be null or a valid VT_UI1 SAFEARRAY for the duration of the call.
unsafe fn read_u8_safearray(psa: *mut SAFEARRAY) -> Result<Vec<u8>> {
    if psa.is_null() {
        return Err(EcError::Backend("NULL SAFEARRAY".into()));
    }
    let dims = unsafe { SafeArrayGetDim(psa) };
    if dims != 1 {
        return Err(EcError::Backend(format!(
            "expected 1-D SAFEARRAY, got {dims}-D"
        )));
    }
    let lb = unsafe { SafeArrayGetLBound(psa, 1) }.map_err(wmi_err("SafeArrayGetLBound"))?;
    let ub = unsafe { SafeArrayGetUBound(psa, 1) }.map_err(wmi_err("SafeArrayGetUBound"))?;
    let len = usize::try_from(i64::from(ub) - i64::from(lb) + 1).unwrap_or(0);
    if len == 0 {
        return Ok(Vec::new());
    }
    let access = unsafe { SafeArrayAccess::new(psa)? };
    // SAFETY: the locked region holds `len` contiguous u8 elements.
    let slice = unsafe { std::slice::from_raw_parts(access.data, len) };
    Ok(slice.to_vec())
}

// ---------------------------------------------------------------------------
// COM apartment guard
// ---------------------------------------------------------------------------

/// Calls `CoUninitialize` on drop; must be created and dropped on one thread.
struct ComApartment;

impl ComApartment {
    fn init_mta() -> Result<Self> {
        // SAFETY: called once on the dedicated worker thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(wmi_err("CoInitializeEx(MTA)"))?;
        // Process-wide security; harmless if the host already set it.
        // SAFETY: all optional pointers are None.
        let sec = unsafe {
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
        };
        match sec {
            Ok(()) => {}
            Err(e) if e.code() == RPC_E_TOO_LATE => {
                debug!("CoInitializeSecurity already set by host process")
            }
            Err(e) => warn!("CoInitializeSecurity failed (continuing with proxy blankets): {e}"),
        }
        Ok(ComApartment)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: paired with the successful CoInitializeEx on this thread.
        unsafe { CoUninitialize() };
    }
}

/// Sets impersonation on a specific interface proxy (blankets are per-proxy,
/// so this must receive the real interface, not a QI'd `IUnknown`).
fn set_blanket<T>(proxy: &T, what: &str) -> Result<()>
where
    for<'a> &'a T: windows::core::Param<IUnknown>,
{
    // SAFETY: proxy is a live COM proxy on the current apartment.
    unsafe {
        CoSetProxyBlanket(
            proxy,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
    }
    .map_err(wmi_err(format!("CoSetProxyBlanket({what})")))
}

// ---------------------------------------------------------------------------
// WMI session (lives only on the worker thread)
// ---------------------------------------------------------------------------

struct WmiSession {
    svc: IWbemServices,
    instance_path: BSTR,
    get_data_in: IWbemClassObject,
    set_data_in: IWbemClassObject,
    package_class: IWbemClassObject,
}

fn get_prop(obj: &IWbemClassObject, name: PCWSTR, ctx: &str) -> Result<Variant> {
    let mut v = Variant::empty();
    // SAFETY: name is a valid NUL-terminated wide string; v is a valid out VARIANT.
    unsafe { obj.Get(name, 0, v.as_mut_ptr(), None, None) }.map_err(wmi_err(ctx))?;
    Ok(v)
}

fn put_prop(obj: &IWbemClassObject, name: PCWSTR, val: &Variant, ctx: &str) -> Result<()> {
    // SAFETY: as above; Put copies the value, `val` keeps ownership.
    unsafe { obj.Put(name, 0, val.as_ptr(), 0) }.map_err(wmi_err(ctx))
}

impl WmiSession {
    fn connect() -> Result<Self> {
        // SAFETY: COM is initialised on this thread by ComApartment.
        let locator: IWbemLocator =
            unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }
                .map_err(wmi_err("CoCreateInstance(WbemLocator)"))?;
        let empty = BSTR::new();
        let svc = unsafe {
            locator.ConnectServer(
                &BSTR::from(WMI_NAMESPACE),
                &empty,
                &empty,
                &empty,
                0,
                &empty,
                None,
            )
        }
        .map_err(wmi_err(format!("ConnectServer({WMI_NAMESPACE})")))?;
        set_blanket(&svc, "IWbemServices")?;

        let instance_path = Self::find_active_instance(&svc)?;
        info!(instance = %instance_path, "found active MSI_ACPI instance");

        let acpi_class = Self::get_class(&svc, MSI_ACPI_CLASS)?;
        let package_class = Self::get_class(&svc, PACKAGE_CLASS)?;
        let get_data_in = Self::method_in_params(&acpi_class, w!("Get_Data"), "Get_Data")?;
        let set_data_in = Self::method_in_params(&acpi_class, w!("Set_Data"), "Set_Data")?;

        Ok(Self {
            svc,
            instance_path,
            get_data_in,
            set_data_in,
            package_class,
        })
    }

    fn find_active_instance(svc: &IWbemServices) -> Result<BSTR> {
        let query = format!("SELECT __RELPATH, InstanceName, Active FROM {MSI_ACPI_CLASS}");
        let en: IEnumWbemClassObject = unsafe {
            svc.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(query.as_str()),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        }
        .map_err(wmi_err("ExecQuery(MSI_ACPI)"))?;
        set_blanket(&en, "IEnumWbemClassObject")?;

        let mut seen = 0usize;
        loop {
            let mut objs: [Option<IWbemClassObject>; 1] = [None];
            let mut returned = 0u32;
            // SAFETY: one output slot, `returned` is a valid out pointer.
            let hr = unsafe { en.Next(ENUM_TIMEOUT_MS, &mut objs, &mut returned) };
            hr.ok().map_err(wmi_err("IEnumWbemClassObject::Next"))?;
            if returned == 0 {
                break;
            }
            let Some(obj) = objs[0].take() else { break };
            seen += 1;
            let active = get_prop(&obj, w!("Active"), "Get(Active)")?
                .as_bool()
                .unwrap_or(false);
            let name = get_prop(&obj, w!("InstanceName"), "Get(InstanceName)")?
                .as_string()
                .unwrap_or_default();
            let relpath = get_prop(&obj, w!("__RELPATH"), "Get(__RELPATH)")?.as_string();
            debug!(%name, active, ?relpath, "MSI_ACPI instance");
            if active {
                if let Some(p) = relpath.filter(|p| !p.is_empty()) {
                    return Ok(BSTR::from(p.as_str()));
                }
            }
        }
        Err(EcError::Backend(format!(
            "no active {MSI_ACPI_CLASS} instance in {WMI_NAMESPACE} ({seen} instance(s) found); \
             is this an MSI laptop with the MSI ACPI/WMI driver?"
        )))
    }

    fn get_class(svc: &IWbemServices, name: &str) -> Result<IWbemClassObject> {
        let mut cls: Option<IWbemClassObject> = None;
        unsafe {
            svc.GetObject(
                &BSTR::from(name),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                Some(&mut cls),
                None,
            )
        }
        .map_err(wmi_err(format!("GetObject({name})")))?;
        cls.ok_or_else(|| EcError::Backend(format!("GetObject({name}) returned no object")))
    }

    fn method_in_params(
        cls: &IWbemClassObject,
        method: PCWSTR,
        label: &str,
    ) -> Result<IWbemClassObject> {
        let mut in_sig: Option<IWbemClassObject> = None;
        unsafe { cls.GetMethod(method, 0, &mut in_sig, std::ptr::null_mut()) }
            .map_err(wmi_err(format!("GetMethod({label})")))?;
        in_sig.ok_or_else(|| EcError::Backend(format!("{label} has no input parameters")))
    }

    fn exec(&self, method: &str, input: Option<&IWbemClassObject>) -> Result<IWbemClassObject> {
        let mut out: Option<IWbemClassObject> = None;
        unsafe {
            self.svc.ExecMethod(
                &self.instance_path,
                &BSTR::from(method),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                input,
                Some(&mut out),
                None,
            )
        }
        .map_err(wmi_err(format!("ExecMethod({method})")))?;
        out.ok_or_else(|| EcError::Backend(format!("{method} returned no output parameters")))
    }

    /// Reads `out.Data.Bytes` from a method's output parameters.
    fn reply_bytes(out: &IWbemClassObject, method: &str) -> Result<Vec<u8>> {
        let data = get_prop(out, w!("Data"), "Get(Data)")?;
        let unk = data
            .to_unknown()
            .ok_or_else(|| EcError::Backend(format!("{method}: Data is not an embedded object")))?;
        let pkg: IWbemClassObject = unk
            .cast()
            .map_err(wmi_err("QueryInterface(IWbemClassObject)"))?;
        get_prop(&pkg, w!("Bytes"), "Get(Data.Bytes)")?.to_u8_vec()
    }

    /// Builds `in.Data = Package_32 { Bytes = payload }` from a cached signature.
    fn build_input(
        &self,
        sig: &IWbemClassObject,
        payload: &[u8; PACKAGE_LEN],
    ) -> Result<IWbemClassObject> {
        let pkg = unsafe { self.package_class.SpawnInstance(0) }
            .map_err(wmi_err("SpawnInstance(Package_32)"))?;
        let bytes = Variant::from_u8_array(OwnedSafeArray::from_bytes(payload)?);
        put_prop(&pkg, w!("Bytes"), &bytes, "Put(Package_32.Bytes)")?;

        let input =
            unsafe { sig.SpawnInstance(0) }.map_err(wmi_err("SpawnInstance(InParameters)"))?;
        let unk: IUnknown = pkg.cast().map_err(wmi_err("QueryInterface(IUnknown)"))?;
        put_prop(
            &input,
            w!("Data"),
            &Variant::from_unknown(unk),
            "Put(InParameters.Data)",
        )?;
        Ok(input)
    }

    fn get_ec(&self) -> Result<String> {
        let out = self.exec("Get_EC", None)?;
        acpi_abi::parse_get_ec(&Self::reply_bytes(&out, "Get_EC")?)
    }

    fn get_data(&self, reg: u8) -> Result<u8> {
        let input = self.build_input(&self.get_data_in, &acpi_abi::request(reg, 0))?;
        let out = self.exec("Get_Data", Some(&input))?;
        acpi_abi::parse_get_data(&Self::reply_bytes(&out, "Get_Data")?)
    }

    fn set_data(&self, reg: u8, val: u8) -> Result<()> {
        let input = self.build_input(&self.set_data_in, &acpi_abi::request(reg, val))?;
        let out = self.exec("Set_Data", Some(&input))?;
        acpi_abi::parse_set_data(&Self::reply_bytes(&out, "Set_Data")?)
    }
}

// ---------------------------------------------------------------------------
// Worker thread + public handle
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum Op {
    Firmware,
    Read(u8),
    Write(u8, u8),
}

#[derive(Debug)]
enum OpOut {
    Firmware(String),
    Byte(u8),
    Done,
}

/// Job lifecycle: queued, not yet claimed by the worker.
const JOB_PENDING: u8 = 0;
/// The worker claimed the job and is (or was) inside the COM call.
const JOB_RUNNING: u8 = 1;
/// The caller timed out before the worker claimed it; never executed.
const JOB_CANCELLED: u8 = 2;

/// Worker side: `PENDING -> RUNNING`. `false` means the caller already
/// cancelled the job, so it must not reach COM/WMI.
fn try_claim_job(state: &AtomicU8) -> bool {
    state
        .compare_exchange(
            JOB_PENDING,
            JOB_RUNNING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// Caller side: `PENDING -> CANCELLED`. `false` means the worker already
/// claimed the job (in flight, outcome unknown).
fn try_cancel_job(state: &AtomicU8) -> bool {
    state
        .compare_exchange(
            JOB_PENDING,
            JOB_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

/// Reads (and the firmware query) fail fast while the worker has been stuck
/// in one COM call for at least `timeout`; writes always queue so urgent
/// ones (e.g. Cooler Boost on) are never dropped.
fn is_read_fast_failed(
    op: Op,
    busy_since: Option<Instant>,
    timeout: Duration,
    now: Instant,
) -> bool {
    matches!(op, Op::Read(_) | Op::Firmware)
        && busy_since.is_some_and(|t| now.saturating_duration_since(t) >= timeout)
}

fn lock_busy(m: &Mutex<Option<Instant>>) -> std::sync::MutexGuard<'_, Option<Instant>> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks the worker busy for the lifetime of one COM call; clears the mark
/// on drop, including on unwind.
struct BusyGuard<'a>(&'a Mutex<Option<Instant>>);

impl<'a> BusyGuard<'a> {
    fn start(m: &'a Mutex<Option<Instant>>) -> Self {
        *lock_busy(m) = Some(Instant::now());
        BusyGuard(m)
    }
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        *lock_busy(self.0) = None;
    }
}

struct Job {
    op: Op,
    state: Arc<AtomicU8>,
    reply: mpsc::SyncSender<Result<OpOut>>,
}

fn worker_main(
    ready: mpsc::SyncSender<Result<String>>,
    jobs: mpsc::Receiver<Job>,
    busy_since: Arc<Mutex<Option<Instant>>>,
) {
    // Drop order matters: `session` (all COM objects) before `_com`.
    let _com = match ComApartment::init_mta() {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let session = match WmiSession::connect() {
        Ok(s) => s,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    if ready.send(Ok(session.instance_path.to_string())).is_err() {
        return;
    }
    drop(ready);

    while let Ok(job) = jobs.recv() {
        if !try_claim_job(&job.state) {
            debug!(op = ?job.op, "skipping WMI job cancelled by its caller");
            continue;
        }
        let res = {
            let _busy = BusyGuard::start(&busy_since);
            match job.op {
                Op::Firmware => session.get_ec().map(OpOut::Firmware),
                Op::Read(reg) => session.get_data(reg).map(OpOut::Byte),
                Op::Write(reg, val) => session.set_data(reg, val).map(|()| OpOut::Done),
            }
        };
        // Caller may have timed out and gone away; that's fine.
        let _ = job.reply.send(res);
    }
    debug!("MSI_ACPI worker shutting down");
}

/// EC backend over `root\WMI` → `MSI_ACPI` (see module docs).
pub struct MsiAcpiBackend {
    jobs: Option<mpsc::Sender<Job>>,
    worker: Option<JoinHandle<()>>,
    instance_path: String,
    call_timeout: Duration,
    /// Set if a call timed out; the worker may be wedged inside WMI, so we
    /// must not block forever joining it on drop. Cleared once a later call
    /// completes successfully.
    wedged: AtomicBool,
    /// When the worker entered the COM call it is currently executing.
    busy_since: Arc<Mutex<Option<Instant>>>,
}

impl std::fmt::Debug for MsiAcpiBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MsiAcpiBackend")
            .field("instance_path", &self.instance_path)
            .field("call_timeout", &self.call_timeout)
            .finish_non_exhaustive()
    }
}

impl MsiAcpiBackend {
    /// Starts the COM worker, connects to WMI and resolves the active instance.
    pub fn connect() -> Result<Self> {
        Self::connect_with_timeout(DEFAULT_CALL_TIMEOUT)
    }

    pub fn connect_with_timeout(call_timeout: Duration) -> Result<Self> {
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let busy_since = Arc::new(Mutex::new(None));
        let worker_busy = Arc::clone(&busy_since);
        let worker = thread::Builder::new()
            .name("msi-acpi-wmi".into())
            .spawn(move || worker_main(ready_tx, jobs_rx, worker_busy))?;

        let init = match ready_rx.recv_timeout(call_timeout.max(Duration::from_secs(30))) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => {
                return Err(EcError::Backend("timed out connecting to WMI".into()))
            }
            Err(RecvTimeoutError::Disconnected) => Err(EcError::Backend(
                "WMI worker thread exited during startup".into(),
            )),
        };
        match init {
            Ok(instance_path) => Ok(Self {
                jobs: Some(jobs_tx),
                worker: Some(worker),
                instance_path,
                call_timeout,
                wedged: AtomicBool::new(false),
                busy_since,
            }),
            Err(e) => {
                drop(jobs_tx);
                let _ = worker.join();
                Err(e)
            }
        }
    }

    /// `__RELPATH` of the `MSI_ACPI` instance in use.
    pub fn instance_path(&self) -> &str {
        &self.instance_path
    }

    fn call(&self, op: Op) -> Result<OpOut> {
        self.call_opts(op, true)
    }

    /// Queues `op` on the worker and waits up to `call_timeout`.
    ///
    /// With `cancel_on_timeout`, a job still queued when the caller gives up
    /// is cancelled and never reaches WMI. Without it, the job stays
    /// `JOB_PENDING` and the worker executes it once the stuck call returns
    /// (used for urgent safety writes such as emergency Cooler Boost ON).
    fn call_opts(&self, op: Op, cancel_on_timeout: bool) -> Result<OpOut> {
        let jobs = self
            .jobs
            .as_ref()
            .ok_or_else(|| EcError::Backend("WMI worker stopped".into()))?;
        let busy_since = *lock_busy(&self.busy_since);
        if is_read_fast_failed(op, busy_since, self.call_timeout, Instant::now()) {
            return Err(EcError::Backend(
                "WMI worker busy (in-flight call exceeded timeout); skipping read".into(),
            ));
        }
        let state = Arc::new(AtomicU8::new(JOB_PENDING));
        let (tx, rx) = mpsc::sync_channel(1);
        jobs.send(Job {
            op,
            state: Arc::clone(&state),
            reply: tx,
        })
        .map_err(|_| EcError::Backend("WMI worker thread is gone".into()))?;
        match rx.recv_timeout(self.call_timeout) {
            Ok(r) => {
                if r.is_ok() {
                    self.wedged.store(false, Ordering::SeqCst);
                }
                r
            }
            Err(RecvTimeoutError::Timeout) => {
                self.wedged.store(true, Ordering::SeqCst);
                if !cancel_on_timeout {
                    // Leave the job JOB_PENDING so the worker still runs it
                    // after the stuck call finishes.
                    return Err(EcError::Backend(format!(
                        "WMI call {op:?} timed out after {:?} (left queued)",
                        self.call_timeout
                    )));
                }
                let outcome = if try_cancel_job(&state) {
                    "cancelled before execution"
                } else {
                    "in flight, outcome unknown"
                };
                Err(EcError::Backend(format!(
                    "WMI call {op:?} timed out after {:?} ({outcome})",
                    self.call_timeout
                )))
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err(EcError::Backend(format!("WMI worker died during {op:?}")))
            }
        }
    }
}

impl EcBackend for MsiAcpiBackend {
    fn read_firmware_version(&self) -> Result<String> {
        match self.call(Op::Firmware)? {
            OpOut::Firmware(s) => Ok(s),
            other => Err(EcError::Backend(format!(
                "unexpected worker reply {other:?}"
            ))),
        }
    }

    fn read_byte(&self, reg: u8) -> Result<u8> {
        match self.call(Op::Read(reg))? {
            OpOut::Byte(b) => Ok(b),
            other => Err(EcError::Backend(format!(
                "unexpected worker reply {other:?}"
            ))),
        }
    }

    fn write_byte(&self, reg: u8, val: u8) -> Result<()> {
        match self.call(Op::Write(reg, val))? {
            OpOut::Done => Ok(()),
            other => Err(EcError::Backend(format!(
                "unexpected worker reply {other:?}"
            ))),
        }
    }

    fn write_byte_uncancelled(&self, reg: u8, val: u8) -> Result<()> {
        self.call_opts(Op::Write(reg, val), false).map(|_| ())
    }
}

impl Drop for MsiAcpiBackend {
    fn drop(&mut self) {
        // Closing the job channel ends the worker loop.
        self.jobs.take();
        if let Some(h) = self.worker.take() {
            if self.wedged.load(Ordering::SeqCst) {
                warn!("WMI worker may be blocked; detaching instead of joining");
            } else if h.join().is_err() {
                warn!("WMI worker thread panicked");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<MsiAcpiBackend>();
    }

    #[test]
    fn variant_and_safearray_raii_roundtrip() {
        // Pure OLE automation calls; no COM apartment required.
        let payload = acpi_abi::request(0x68, 0x2A);
        let v = Variant::from_u8_array(OwnedSafeArray::from_bytes(&payload).unwrap());
        assert_eq!(v.vt(), VARENUM(VT_ARRAY.0 | VT_UI1.0));
        assert_eq!(v.to_u8_vec().unwrap(), payload.to_vec());
        assert!(v.as_bool().is_none());
        assert!(v.as_string().is_none());
        assert!(v.to_unknown().is_none());
        drop(v);

        let empty = Variant::empty();
        assert!(empty.to_u8_vec().is_err());

        // Dropping an un-wrapped array must destroy it.
        drop(OwnedSafeArray::from_bytes(&[1, 2, 3]).unwrap());
        assert!(OwnedSafeArray::from_bytes(&[]).is_ok());
    }

    #[test]
    fn job_claim_and_cancel_are_mutually_exclusive() {
        // Worker first: claimed, the caller can no longer cancel.
        let s = AtomicU8::new(JOB_PENDING);
        assert!(try_claim_job(&s));
        assert_eq!(s.load(Ordering::Acquire), JOB_RUNNING);
        assert!(!try_cancel_job(&s));
        assert!(!try_claim_job(&s), "a job is claimed at most once");
        assert_eq!(s.load(Ordering::Acquire), JOB_RUNNING);

        // Caller first: cancelled, the worker must skip it.
        let s = AtomicU8::new(JOB_PENDING);
        assert!(try_cancel_job(&s));
        assert_eq!(s.load(Ordering::Acquire), JOB_CANCELLED);
        assert!(!try_claim_job(&s));
        assert!(!try_cancel_job(&s));
        assert_eq!(s.load(Ordering::Acquire), JOB_CANCELLED);
    }

    #[test]
    fn reads_fail_fast_only_when_worker_is_stuck_past_timeout() {
        let timeout = Duration::from_secs(10);
        let now = Instant::now() + Duration::from_secs(60);
        let stuck = Some(now - timeout);
        let fresh = Some(now - Duration::from_secs(3));
        for op in [Op::Read(0x68), Op::Firmware] {
            assert!(is_read_fast_failed(op, stuck, timeout, now), "{op:?}");
            assert!(!is_read_fast_failed(op, fresh, timeout, now), "{op:?}");
            assert!(!is_read_fast_failed(op, None, timeout, now), "{op:?}");
        }
        // Writes always queue.
        assert!(!is_read_fast_failed(
            Op::Write(0x98, 0x80),
            stuck,
            timeout,
            now
        ));
        // A busy mark "in the future" never trips the fast-fail.
        assert!(!is_read_fast_failed(
            Op::Read(0x68),
            Some(now + Duration::from_secs(1)),
            timeout,
            now
        ));
    }

    /// A backend whose "worker" never serves jobs: the test holds the queue.
    fn stalled_backend(call_timeout: Duration) -> (MsiAcpiBackend, mpsc::Receiver<Job>) {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let backend = MsiAcpiBackend {
            jobs: Some(jobs_tx),
            worker: None,
            instance_path: "test".into(),
            call_timeout,
            wedged: AtomicBool::new(false),
            busy_since: Arc::new(Mutex::new(None)),
        };
        (backend, jobs_rx)
    }

    #[test]
    fn uncancelled_write_timeout_leaves_job_pending() {
        let (backend, jobs) = stalled_backend(Duration::from_millis(20));
        let err = backend.write_byte_uncancelled(0x98, 0x80).unwrap_err();
        assert!(err.to_string().contains("left queued"), "{err}");
        let job = jobs.try_recv().expect("write must stay queued");
        assert!(matches!(job.op, Op::Write(0x98, 0x80)));
        assert_eq!(job.state.load(Ordering::Acquire), JOB_PENDING);
        // The worker can still claim and execute it later.
        assert!(try_claim_job(&job.state));
    }

    #[test]
    fn cancelling_write_timeout_cancels_queued_job() {
        let (backend, jobs) = stalled_backend(Duration::from_millis(20));
        let err = backend.write_byte(0x98, 0x80).unwrap_err();
        assert!(
            err.to_string().contains("cancelled before execution"),
            "{err}"
        );
        let job = jobs.try_recv().expect("job was queued");
        assert_eq!(job.state.load(Ordering::Acquire), JOB_CANCELLED);
        assert!(!try_claim_job(&job.state));
    }

    #[test]
    fn busy_guard_clears_on_drop_and_unwind() {
        let m = Mutex::new(None);
        {
            let _g = BusyGuard::start(&m);
            assert!(lock_busy(&m).is_some());
        }
        assert!(lock_busy(&m).is_none());

        let m = Arc::new(Mutex::new(None));
        let m2 = Arc::clone(&m);
        let r = thread::spawn(move || {
            let _g = BusyGuard::start(&m2);
            panic!("simulated COM panic");
        })
        .join();
        assert!(r.is_err());
        assert!(lock_busy(&m).is_none());
    }
}
