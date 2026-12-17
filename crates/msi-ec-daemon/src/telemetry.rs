//! Session-0 safe OS sensors: no driver, no user session required.
//!
//! * [`CpuLoadSampler`]: system-wide CPU utilisation from `GetSystemTimes`
//!   deltas (`1 - Δidle / (Δkernel + Δuser)`; kernel time includes idle).
//! * [`PowerSampler`]: `ac_online` / `battery_pct` from `GetSystemPowerStatus`
//!   (instant), plus `charge_rate_mw` from `root\WMI` → `BatteryStatus`,
//!   polled on a dedicated COM worker thread so a slow WMI provider never
//!   stalls the policy tick. When WMI is unavailable (or disabled for
//!   mock/test runs) the rate gracefully reads as `0`.
//! * [`read_battery_health`]: design / full-charge capacity and cycle count
//!   via the battery class driver IOCTLs. Cached by [`PowerSampler`] (read at
//!   startup, refreshed every [`BATTERY_HEALTH_REFRESH`] by the background
//!   worker) so the policy tick never issues an IOCTL.
//!
//! [`OsSensors`] abstracts both so the runtime can run against
//! [`FixedSensors`] in tests.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tracing::{debug, info, warn};

/// One sample of every OS-side signal the policy uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OsSample {
    pub ac_online: bool,
    pub battery_pct: u8,
    /// Positive while charging, negative while discharging (mW).
    pub charge_rate_mw: i32,
    /// 0.0..=100.0
    pub cpu_util_pct: f32,
    /// Cached battery wear data (all `None` when unknown).
    pub battery_health: BatteryHealth,
}

impl Default for OsSample {
    fn default() -> Self {
        Self {
            ac_online: true,
            battery_pct: 100,
            charge_rate_mw: 0,
            cpu_util_pct: 0.0,
            battery_health: BatteryHealth::default(),
        }
    }
}

/// Aggregated battery wear data across every battery in the system.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BatteryHealth {
    /// Sum of design capacities (mWh).
    pub design_capacity_mwh: Option<u32>,
    /// Sum of full-charge capacities (mWh).
    pub full_capacity_mwh: Option<u32>,
    /// `full / design * 100`; not clamped above 100 (new cells can exceed it).
    pub health_pct: Option<f32>,
    /// Sum of cycle counts; `None` when the firmware reports `0`.
    pub cycle_count: Option<u32>,
}

/// `BATTERY_CAPACITY_RELATIVE`: capacities are relative (%), not mWh.
const BATTERY_CAPACITY_RELATIVE: u32 = 0x4000_0000;

/// Aggregates raw `BATTERY_INFORMATION` tuples
/// `(capabilities, designed_capacity, full_charged_capacity, cycle_count)`.
///
/// Entries reporting relative capacities, or an unknown / zero design or
/// full capacity, are skipped. Returns all-`None` if nothing usable remains.
pub fn aggregate_battery_health(entries: &[(u32, u32, u32, u32)]) -> BatteryHealth {
    let usable = |d: u32| d != 0 && d != u32::MAX;
    let (mut designed, mut full, mut cycles, mut n) = (0u64, 0u64, 0u64, 0usize);
    for &(caps, d, f, c) in entries {
        if caps & BATTERY_CAPACITY_RELATIVE != 0 || !usable(d) || !usable(f) {
            continue;
        }
        designed += u64::from(d);
        full += u64::from(f);
        cycles += u64::from(c);
        n += 1;
    }
    if n == 0 {
        return BatteryHealth::default();
    }
    let sat = |v: u64| u32::try_from(v).unwrap_or(u32::MAX);
    BatteryHealth {
        design_capacity_mwh: Some(sat(designed)),
        full_capacity_mwh: Some(sat(full)),
        health_pct: Some(((full as f64 / designed as f64) * 100.0).max(0.0) as f32),
        cycle_count: (cycles > 0).then(|| sat(cycles)),
    }
}

/// Reads [`BatteryHealth`] from the battery class driver. Never panics;
/// returns all-`None` when no battery (or no usable data) is found.
#[cfg(windows)]
pub fn read_battery_health() -> BatteryHealth {
    aggregate_battery_health(&battery_ioctl::query_all())
}

/// Reads [`BatteryHealth`]; always empty off Windows.
#[cfg(not(windows))]
pub fn read_battery_health() -> BatteryHealth {
    BatteryHealth::default()
}

#[cfg(windows)]
mod battery_ioctl {
    //! `SetupDi*` enumeration of battery device interfaces plus
    //! `IOCTL_BATTERY_QUERY_TAG` / `IOCTL_BATTERY_QUERY_INFORMATION`.

    use std::ffi::c_void;
    use std::mem::{offset_of, size_of};
    use std::ptr::{addr_of, addr_of_mut};

    use tracing::debug;
    use windows::core::{GUID, PCWSTR};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
        SetupDiGetDeviceInterfaceDetailW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
        SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    };
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::DeviceIoControl;

    /// `GUID_DEVCLASS_BATTERY` (identical to `GUID_DEVICE_BATTERY`).
    static GUID_DEVCLASS_BATTERY: GUID = GUID::from_u128(0x72631e54_78a4_11d0_bcf7_00aa00b7b32a);
    const IOCTL_BATTERY_QUERY_TAG: u32 = 0x0029_4040;
    const IOCTL_BATTERY_QUERY_INFORMATION: u32 = 0x0029_4044;
    /// `BatteryInformation` level of `BATTERY_QUERY_INFORMATION_LEVEL`.
    const BATTERY_INFORMATION_LEVEL: i32 = 0;
    /// Sanity bound on enumerated batteries.
    const MAX_BATTERIES: u32 = 16;
    /// Sanity bound on a device interface detail buffer (bytes).
    const MAX_DETAIL_BYTES: u32 = 32 * 1024;

    /// `BATTERY_QUERY_INFORMATION`.
    #[repr(C)]
    #[derive(Debug, Default)]
    #[allow(dead_code)] // FFI layout: fields are read by the driver.
    struct BatteryQueryInformation {
        battery_tag: u32,
        information_level: i32,
        at_rate: i32,
    }

    /// `BATTERY_INFORMATION`.
    #[repr(C)]
    #[derive(Debug, Default)]
    #[allow(dead_code)] // FFI layout: not every field is consumed.
    struct BatteryInformation {
        capabilities: u32,
        technology: u8,
        reserved: [u8; 3],
        chemistry: [u8; 4],
        designed_capacity: u32,
        full_charged_capacity: u32,
        default_alert1: u32,
        default_alert2: u32,
        critical_bias: u32,
        cycle_count: u32,
    }

    struct DevInfo(HDEVINFO);
    impl Drop for DevInfo {
        fn drop(&mut self) {
            // SAFETY: owned device information set from SetupDiGetClassDevsW.
            let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: owned handle from CreateFileW.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// `(capabilities, designed, full, cycles)` for every readable battery.
    pub(super) fn query_all() -> Vec<(u32, u32, u32, u32)> {
        // SAFETY: valid GUID pointer; null enumerator / parent window.
        let set = match unsafe {
            SetupDiGetClassDevsW(
                Some(addr_of!(GUID_DEVCLASS_BATTERY)),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        } {
            Ok(h) => DevInfo(h),
            Err(e) => {
                debug!("SetupDiGetClassDevsW(battery) failed: {e}");
                return Vec::new();
            }
        };

        let mut out = Vec::new();
        for index in 0..MAX_BATTERIES {
            let mut did = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            // SAFETY: live set, valid GUID and out-struct with cbSize set.
            let r = unsafe {
                SetupDiEnumDeviceInterfaces(
                    set.0,
                    None,
                    addr_of!(GUID_DEVCLASS_BATTERY),
                    index,
                    &mut did,
                )
            };
            if r.is_err() {
                break; // ERROR_NO_MORE_ITEMS (or a hard failure).
            }
            let Some(path) = interface_path(&set, &did) else {
                continue;
            };
            if let Some(e) = query_battery(&path) {
                out.push(e);
            }
        }
        out
    }

    /// NUL-terminated device path of one battery interface.
    fn interface_path(set: &DevInfo, did: &SP_DEVICE_INTERFACE_DATA) -> Option<Vec<u16>> {
        let mut required = 0u32;
        // SAFETY: size query only (no detail buffer); fails with
        // ERROR_INSUFFICIENT_BUFFER while filling `required`.
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                set.0,
                did,
                None,
                0,
                Some(addr_of_mut!(required)),
                None,
            )
        };
        let header = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        if (required as usize) < header || required > MAX_DETAIL_BYTES {
            return None;
        }
        // u64 backing storage keeps the struct suitably aligned.
        let mut buf = vec![0u64; (required as usize).div_ceil(size_of::<u64>())];
        let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        // SAFETY: `buf` holds at least `required >= header` zeroed bytes.
        unsafe { addr_of_mut!((*detail).cbSize).write(header as u32) };
        // SAFETY: `detail` points to `required` writable, aligned bytes.
        unsafe { SetupDiGetDeviceInterfaceDetailW(set.0, did, Some(detail), required, None, None) }
            .map_err(|e| debug!("SetupDiGetDeviceInterfaceDetailW failed: {e}"))
            .ok()?;

        let path_offset = offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
        let max_chars = (required as usize).saturating_sub(path_offset) / size_of::<u16>();
        // SAFETY: the path lies within `buf` (`path_offset + 2 * max_chars <= required`).
        let chars = unsafe {
            std::slice::from_raw_parts(
                buf.as_ptr().cast::<u8>().add(path_offset).cast::<u16>(),
                max_chars,
            )
        };
        let len = chars.iter().position(|&c| c == 0)?;
        if len == 0 {
            return None;
        }
        let mut path = chars[..len].to_vec();
        path.push(0);
        Some(path)
    }

    /// Opens one battery and returns its raw `BATTERY_INFORMATION` fields.
    fn query_battery(path: &[u16]) -> Option<(u32, u32, u32, u32)> {
        // SAFETY: `path` is NUL-terminated and outlives the call.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(path.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|e| debug!("CreateFileW(battery) failed: {e}"))
        .ok()?;
        let handle = OwnedHandle(handle);

        let wait_ms: u32 = 0;
        let mut tag: u32 = 0;
        let mut returned: u32 = 0;
        // SAFETY: in/out buffers are live locals of the declared sizes.
        unsafe {
            DeviceIoControl(
                handle.0,
                IOCTL_BATTERY_QUERY_TAG,
                Some(addr_of!(wait_ms).cast::<c_void>()),
                size_of::<u32>() as u32,
                Some(addr_of_mut!(tag).cast::<c_void>()),
                size_of::<u32>() as u32,
                Some(addr_of_mut!(returned)),
                None,
            )
        }
        .map_err(|e| debug!("IOCTL_BATTERY_QUERY_TAG failed: {e}"))
        .ok()?;
        if tag == 0 {
            return None; // BATTERY_TAG_INVALID: no battery in this slot.
        }

        let query = BatteryQueryInformation {
            battery_tag: tag,
            information_level: BATTERY_INFORMATION_LEVEL,
            at_rate: 0,
        };
        let mut info = BatteryInformation::default();
        // SAFETY: in/out buffers are live locals of the declared sizes.
        unsafe {
            DeviceIoControl(
                handle.0,
                IOCTL_BATTERY_QUERY_INFORMATION,
                Some(addr_of!(query).cast::<c_void>()),
                size_of::<BatteryQueryInformation>() as u32,
                Some(addr_of_mut!(info).cast::<c_void>()),
                size_of::<BatteryInformation>() as u32,
                Some(addr_of_mut!(returned)),
                None,
            )
        }
        .map_err(|e| debug!("IOCTL_BATTERY_QUERY_INFORMATION failed: {e}"))
        .ok()?;
        if (returned as usize) < size_of::<BatteryInformation>() {
            return None;
        }
        debug!(
            technology = info.technology,
            chemistry = %String::from_utf8_lossy(&info.chemistry),
            designed = info.designed_capacity,
            full = info.full_charged_capacity,
            cycles = info.cycle_count,
            "battery information"
        );
        Some((
            info.capabilities,
            info.designed_capacity,
            info.full_charged_capacity,
            info.cycle_count,
        ))
    }
}

/// Source of [`OsSample`]s; called once per policy tick.
pub trait OsSensors: Send {
    fn sample(&mut self) -> OsSample;
}

/// Always returns the same sample (tests, `--mock`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FixedSensors(pub OsSample);

impl OsSensors for FixedSensors {
    fn sample(&mut self) -> OsSample {
        self.0
    }
}

// ---------------------------------------------------------------------------
// CPU load
// ---------------------------------------------------------------------------

/// Raw `GetSystemTimes` counters in 100 ns units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CpuTimes {
    pub idle: u64,
    pub kernel: u64,
    pub user: u64,
}

impl CpuTimes {
    /// Utilisation between two samples, clamped to `0.0..=100.0`.
    /// Returns `0.0` if no time elapsed or the counters went backwards.
    pub fn utilization_since(&self, prev: &CpuTimes) -> f32 {
        let idle = self.idle.saturating_sub(prev.idle);
        let total = self.kernel.saturating_sub(prev.kernel) + self.user.saturating_sub(prev.user);
        if total == 0 {
            return 0.0;
        }
        let busy = total.saturating_sub(idle);
        ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
    }
}

/// System-wide CPU utilisation between consecutive [`sample`](Self::sample) calls.
#[derive(Debug, Default)]
pub struct CpuLoadSampler {
    prev: Option<CpuTimes>,
    last: f32,
}

impl CpuLoadSampler {
    /// Takes the baseline sample immediately so the first
    /// [`sample`](Self::sample) has a meaningful interval.
    pub fn new() -> Self {
        Self {
            prev: read_cpu_times().ok(),
            last: 0.0,
        }
    }

    /// Utilisation (%) since the previous call. On API failure the last good
    /// value is returned.
    pub fn sample(&mut self) -> f32 {
        match read_cpu_times() {
            Ok(cur) => {
                if let Some(prev) = self.prev {
                    self.last = cur.utilization_since(&prev);
                }
                self.prev = Some(cur);
            }
            Err(e) => warn!("GetSystemTimes failed: {e}"),
        }
        self.last
    }
}

#[cfg(windows)]
fn read_cpu_times() -> std::io::Result<CpuTimes> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;

    fn ft(f: FILETIME) -> u64 {
        (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
    }
    let (mut idle, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: three valid out-pointers.
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(CpuTimes {
        idle: ft(idle),
        kernel: ft(kernel),
        user: ft(user),
    })
}

#[cfg(not(windows))]
fn read_cpu_times() -> std::io::Result<CpuTimes> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "GetSystemTimes is Windows-only",
    ))
}

// ---------------------------------------------------------------------------
// Power
// ---------------------------------------------------------------------------

/// `GetSystemPowerStatus` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerStatus {
    pub ac_online: bool,
    pub battery_pct: u8,
}

/// Maps raw `SYSTEM_POWER_STATUS` fields. Unknown AC status (255) is treated
/// as online (desktop / no battery driver); unknown percentage as 100.
pub fn decode_power_status(ac_line_status: u8, battery_life_percent: u8) -> PowerStatus {
    PowerStatus {
        ac_online: ac_line_status != 0,
        battery_pct: if battery_life_percent > 100 {
            100
        } else {
            battery_life_percent
        },
    }
}

#[cfg(windows)]
fn read_power_status() -> std::io::Result<PowerStatus> {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut s = SYSTEM_POWER_STATUS::default();
    // SAFETY: valid out-pointer.
    unsafe { GetSystemPowerStatus(&mut s) }.map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(decode_power_status(s.ACLineStatus, s.BatteryLifePercent))
}

#[cfg(not(windows))]
fn read_power_status() -> std::io::Result<PowerStatus> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "GetSystemPowerStatus is Windows-only",
    ))
}

/// How often the WMI worker refreshes `charge_rate_mw`.
const CHARGE_RATE_POLL: Duration = Duration::from_secs(5);

/// How often the background worker refreshes the cached [`BatteryHealth`]
/// (capacity / cycle data changes very slowly).
pub const BATTERY_HEALTH_REFRESH: Duration = Duration::from_secs(30 * 60);

struct ChargeRateWorker {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

/// AC / battery / charge-rate sampler. See module docs.
pub struct PowerSampler {
    charge_rate: Arc<AtomicI32>,
    wmi_ok: Arc<AtomicBool>,
    health: Arc<Mutex<BatteryHealth>>,
    worker: Option<ChargeRateWorker>,
    last: PowerStatus,
}

impl std::fmt::Debug for PowerSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PowerSampler")
            .field("charge_rate_mw", &self.charge_rate.load(Ordering::Relaxed))
            .field("wmi_ok", &self.wmi_ok.load(Ordering::Relaxed))
            .field("battery_health", &self.battery_health())
            .field("last", &self.last)
            .finish()
    }
}

impl PowerSampler {
    /// `use_wmi = false` disables the background worker: the charge rate
    /// then always reads `0` and battery health is read once here and never
    /// refreshed (mock / test mode).
    pub fn new(use_wmi: bool) -> Self {
        let charge_rate = Arc::new(AtomicI32::new(0));
        let wmi_ok = Arc::new(AtomicBool::new(false));
        let initial = read_battery_health();
        if initial.health_pct.is_some() {
            info!(
                design_mwh = ?initial.design_capacity_mwh,
                full_mwh = ?initial.full_capacity_mwh,
                health_pct = ?initial.health_pct,
                cycles = ?initial.cycle_count,
                "battery health"
            );
        }
        let health = Arc::new(Mutex::new(initial));
        let worker = if use_wmi {
            spawn_charge_rate_worker(
                Arc::clone(&charge_rate),
                Arc::clone(&wmi_ok),
                Arc::clone(&health),
            )
        } else {
            None
        };
        Self {
            charge_rate,
            wmi_ok,
            health,
            worker,
            last: PowerStatus {
                ac_online: true,
                battery_pct: 100,
            },
        }
    }

    /// Latest cached [`BatteryHealth`] (no I/O).
    pub fn battery_health(&self) -> BatteryHealth {
        *self.health.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the last WMI `BatteryStatus` query succeeded.
    pub fn wmi_available(&self) -> bool {
        self.wmi_ok.load(Ordering::Relaxed)
    }

    /// Instant AC/battery status (last good value on API failure).
    pub fn power_status(&mut self) -> PowerStatus {
        match read_power_status() {
            Ok(s) => self.last = s,
            Err(e) => debug!("GetSystemPowerStatus failed: {e}"),
        }
        self.last
    }

    /// Latest charge rate (mW), refreshed in the background; `0` if unknown.
    pub fn charge_rate_mw(&self) -> i32 {
        self.charge_rate.load(Ordering::Relaxed)
    }
}

impl Drop for PowerSampler {
    fn drop(&mut self) {
        if let Some(mut w) = self.worker.take() {
            w.stop.take();
            if let Some(t) = w.thread.take() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(windows)]
fn spawn_charge_rate_worker(
    rate: Arc<AtomicI32>,
    ok: Arc<AtomicBool>,
    health: Arc<Mutex<BatteryHealth>>,
) -> Option<ChargeRateWorker> {
    let (tx, rx) = mpsc::channel::<()>();
    let t = thread::Builder::new()
        .name("battery-wmi".into())
        .spawn(move || battery_wmi::worker(rate, ok, health, rx));
    match t {
        Ok(t) => Some(ChargeRateWorker {
            stop: Some(tx),
            thread: Some(t),
        }),
        Err(e) => {
            warn!("could not start BatteryStatus worker: {e}; charge rate will read 0");
            None
        }
    }
}

#[cfg(not(windows))]
fn spawn_charge_rate_worker(
    _: Arc<AtomicI32>,
    _: Arc<AtomicBool>,
    _: Arc<Mutex<BatteryHealth>>,
) -> Option<ChargeRateWorker> {
    None
}

/// Combines a [`BatteryStatus`](battery_wmi) row set into one signed rate.
/// Each battery contributes `+ChargeRate` while charging, `-DischargeRate`
/// while discharging, else `0`.
pub fn combine_battery_rates(rows: &[(bool, u32, bool, u32)]) -> i32 {
    rows.iter()
        .map(|&(charging, charge, discharging, discharge)| {
            if discharging {
                -(i64::from(discharge))
            } else if charging {
                i64::from(charge)
            } else {
                0
            }
        })
        .sum::<i64>()
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

#[cfg(windows)]
mod battery_wmi {
    //! Minimal COM/WMI client for `root\WMI` → `BatteryStatus`.

    use super::*;
    use windows::core::BSTR;
    use windows::Win32::Foundation::RPC_E_TOO_LATE;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoInitializeSecurity, CoSetProxyBlanket, CoUninitialize,
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
        RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
    };
    use windows::Win32::System::Variant::{VariantClear, VARIANT, VT_BOOL, VT_I4, VT_UI4};
    use windows::Win32::System::Wmi::{
        IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
        WBEM_FLAG_RETURN_IMMEDIATELY,
    };

    const RPC_C_AUTHN_WINNT: u32 = 10;
    const RPC_C_AUTHZ_NONE: u32 = 0;
    const ENUM_TIMEOUT_MS: i32 = 5_000;
    const QUERY: &str =
        "SELECT Charging, ChargeRate, Discharging, DischargeRate FROM BatteryStatus";

    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: paired with a successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }

    struct Var(VARIANT);
    impl Drop for Var {
        fn drop(&mut self) {
            // SAFETY: owned VARIANT.
            let _ = unsafe { VariantClear(&mut self.0) };
        }
    }
    impl Var {
        fn as_u32(&self) -> u32 {
            // SAFETY: discriminant checked before reading the union member.
            unsafe {
                let inner = &self.0.Anonymous.Anonymous;
                match inner.vt {
                    VT_I4 => inner.Anonymous.lVal as u32,
                    VT_UI4 => inner.Anonymous.ulVal,
                    _ => 0,
                }
            }
        }
        fn as_bool(&self) -> bool {
            // SAFETY: discriminant checked.
            unsafe {
                let inner = &self.0.Anonymous.Anonymous;
                inner.vt == VT_BOOL && inner.Anonymous.boolVal.as_bool()
            }
        }
    }

    fn get(obj: &IWbemClassObject, name: &str) -> windows::core::Result<Var> {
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
        }?;
        Ok(v)
    }

    fn blanket<T>(proxy: &T) -> windows::core::Result<()>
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

    fn connect() -> windows::core::Result<IWbemServices> {
        // SAFETY: COM initialised on this thread.
        let locator: IWbemLocator =
            unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }?;
        let empty = BSTR::new();
        let svc = unsafe {
            locator.ConnectServer(
                &BSTR::from(r"ROOT\WMI"),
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

    fn query(svc: &IWbemServices) -> windows::core::Result<i32> {
        // SAFETY: valid BSTR arguments.
        let en = unsafe {
            svc.ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(QUERY),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
        }?;
        blanket(&en)?;
        let mut rows = Vec::new();
        loop {
            let mut objs: [Option<IWbemClassObject>; 1] = [None];
            let mut returned = 0u32;
            // SAFETY: one output slot and a valid count pointer.
            unsafe { en.Next(ENUM_TIMEOUT_MS, &mut objs, &mut returned) }.ok()?;
            let Some(obj) = objs[0].take().filter(|_| returned != 0) else {
                break;
            };
            rows.push((
                get(&obj, "Charging")?.as_bool(),
                get(&obj, "ChargeRate")?.as_u32(),
                get(&obj, "Discharging")?.as_bool(),
                get(&obj, "DischargeRate")?.as_u32(),
            ));
        }
        if rows.is_empty() {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_FAIL,
                "no BatteryStatus instances",
            ));
        }
        Ok(combine_battery_rates(&rows))
    }

    pub(super) fn worker(
        rate: Arc<AtomicI32>,
        ok: Arc<AtomicBool>,
        health: Arc<Mutex<BatteryHealth>>,
        stop: mpsc::Receiver<()>,
    ) {
        // SAFETY: first COM call on this dedicated thread.
        if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            warn!("BatteryStatus worker: CoInitializeEx failed: {e}; charge rate will read 0");
            return;
        }
        let _com = Com;
        // SAFETY: all-default process security; RPC_E_TOO_LATE if already set.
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
            Err(e) => debug!("CoInitializeSecurity: {e}"),
        }

        let mut svc: Option<IWbemServices> = None;
        let mut warned = false;
        // PowerSampler::new already read battery health once.
        let mut health_read_at = std::time::Instant::now();
        loop {
            if health_read_at.elapsed() >= BATTERY_HEALTH_REFRESH {
                let h = read_battery_health();
                debug!(?h, "battery health refreshed");
                *health.lock().unwrap_or_else(|p| p.into_inner()) = h;
                health_read_at = std::time::Instant::now();
            }
            if svc.is_none() {
                svc = connect()
                    .map_err(|e| debug!("BatteryStatus connect failed: {e}"))
                    .ok();
            }
            let result = svc.as_ref().map(query);
            match result {
                Some(Ok(mw)) => {
                    rate.store(mw, Ordering::Relaxed);
                    if !ok.swap(true, Ordering::Relaxed) {
                        info!(charge_rate_mw = mw, "BatteryStatus WMI available");
                    }
                }
                other => {
                    if let Some(Err(e)) = other {
                        if !warned {
                            warn!("BatteryStatus query failed ({e}); charge rate falls back to 0");
                            warned = true;
                        }
                        svc = None;
                    }
                    rate.store(0, Ordering::Relaxed);
                    ok.store(false, Ordering::Relaxed);
                }
            }
            match stop.recv_timeout(CHARGE_RATE_POLL) {
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                _ => break,
            }
        }
        // COM objects must be released before CoUninitialize (_com drops last).
        drop(svc);
    }
}

// ---------------------------------------------------------------------------
// Composite native sensors
// ---------------------------------------------------------------------------

/// Real OS sensors: [`CpuLoadSampler`] + [`PowerSampler`].
#[derive(Debug)]
pub struct NativeSensors {
    cpu: CpuLoadSampler,
    power: PowerSampler,
}

impl NativeSensors {
    /// `use_wmi = false` keeps CPU/AC/battery real but pins the charge rate to 0.
    pub fn new(use_wmi: bool) -> Self {
        Self {
            cpu: CpuLoadSampler::new(),
            power: PowerSampler::new(use_wmi),
        }
    }
}

impl OsSensors for NativeSensors {
    fn sample(&mut self) -> OsSample {
        let p = self.power.power_status();
        OsSample {
            ac_online: p.ac_online,
            battery_pct: p.battery_pct,
            charge_rate_mw: self.power.charge_rate_mw(),
            cpu_util_pct: self.cpu.sample(),
            battery_health: self.power.battery_health(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utilization_math() {
        let a = CpuTimes {
            idle: 100,
            kernel: 300,
            user: 100,
        };
        // +100 idle, +200 kernel (incl. idle), +200 user -> busy 300 / 400.
        let b = CpuTimes {
            idle: 200,
            kernel: 500,
            user: 300,
        };
        assert!((b.utilization_since(&a) - 75.0).abs() < 1e-4);
        assert_eq!(a.utilization_since(&a), 0.0);
        // Counters going backwards never produce garbage.
        assert_eq!(a.utilization_since(&b), 0.0);
        let all_idle = CpuTimes {
            idle: 300,
            kernel: 500,
            user: 100,
        };
        assert_eq!(all_idle.utilization_since(&a), 0.0);
    }

    #[test]
    fn power_status_decoding() {
        assert_eq!(
            decode_power_status(1, 80),
            PowerStatus {
                ac_online: true,
                battery_pct: 80
            }
        );
        assert_eq!(
            decode_power_status(0, 15),
            PowerStatus {
                ac_online: false,
                battery_pct: 15
            }
        );
        assert_eq!(
            decode_power_status(255, 255),
            PowerStatus {
                ac_online: true,
                battery_pct: 100
            }
        );
    }

    #[test]
    fn battery_rate_sign_convention() {
        assert_eq!(combine_battery_rates(&[]), 0);
        assert_eq!(combine_battery_rates(&[(true, 25_000, false, 0)]), 25_000);
        assert_eq!(combine_battery_rates(&[(false, 0, true, 9_000)]), -9_000);
        assert_eq!(combine_battery_rates(&[(false, 123, false, 456)]), 0);
        assert_eq!(
            combine_battery_rates(&[(true, 10_000, false, 0), (false, 0, true, 4_000)]),
            6_000
        );
    }

    #[test]
    fn battery_health_aggregation() {
        // Nothing usable.
        assert_eq!(aggregate_battery_health(&[]), BatteryHealth::default());

        // Single battery, 92% health.
        let h = aggregate_battery_health(&[(0x8000_0000, 50_000, 46_000, 120)]);
        assert_eq!(h.design_capacity_mwh, Some(50_000));
        assert_eq!(h.full_capacity_mwh, Some(46_000));
        assert!((h.health_pct.unwrap() - 92.0).abs() < 1e-4);
        assert_eq!(h.cycle_count, Some(120));

        // A zero cycle count is reported as unknown.
        let h = aggregate_battery_health(&[(0, 50_000, 40_000, 0)]);
        assert_eq!(h.cycle_count, None);
        assert!((h.health_pct.unwrap() - 80.0).abs() < 1e-4);

        // New cells may exceed design capacity: not clamped.
        let h = aggregate_battery_health(&[(0, 50_000, 52_000, 3)]);
        assert!((h.health_pct.unwrap() - 104.0).abs() < 1e-4);

        // Relative-capacity and unknown/zero entries are skipped.
        let skipped = [
            (BATTERY_CAPACITY_RELATIVE, 100, 90, 5),
            (0, 0, 40_000, 5),
            (0, u32::MAX, 40_000, 5),
            (0, 50_000, 0, 5),
            (0, 50_000, u32::MAX, 5),
        ];
        assert_eq!(aggregate_battery_health(&skipped), BatteryHealth::default());

        // Multiple batteries sum; skipped ones don't contribute.
        let mut entries = skipped.to_vec();
        entries.push((0, 30_000, 27_000, 100));
        entries.push((0, 20_000, 18_000, 50));
        let h = aggregate_battery_health(&entries);
        assert_eq!(h.design_capacity_mwh, Some(50_000));
        assert_eq!(h.full_capacity_mwh, Some(45_000));
        assert!((h.health_pct.unwrap() - 90.0).abs() < 1e-4);
        assert_eq!(h.cycle_count, Some(150));

        // Sums saturate instead of overflowing.
        let big = aggregate_battery_health(&[(0, u32::MAX - 1, u32::MAX - 1, 1); 3]);
        assert_eq!(big.design_capacity_mwh, Some(u32::MAX));
        assert!((big.health_pct.unwrap() - 100.0).abs() < 1e-4);
    }

    #[test]
    fn read_battery_health_does_not_panic() {
        let h = read_battery_health();
        if let Some(p) = h.health_pct {
            assert!(p.is_finite() && p > 0.0, "{h:?}");
            assert!(h.design_capacity_mwh.is_some() && h.full_capacity_mwh.is_some());
        } else {
            assert_eq!(h, BatteryHealth::default());
        }
        // Cached copy is served without I/O.
        let p = PowerSampler::new(false);
        let _ = p.battery_health();
        assert_eq!(
            FixedSensors::default().sample().battery_health,
            BatteryHealth::default()
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_samplers_work_in_test_mode() {
        let mut cpu = CpuLoadSampler::new();
        std::thread::sleep(Duration::from_millis(20));
        let u = cpu.sample();
        assert!((0.0..=100.0).contains(&u), "{u}");

        let mut p = PowerSampler::new(false);
        let s = p.power_status();
        assert!(s.battery_pct <= 100);
        assert_eq!(p.charge_rate_mw(), 0);
        assert!(!p.wmi_available());

        let mut n = NativeSensors::new(false);
        let s = n.sample();
        assert_eq!(s.charge_rate_mw, 0);
    }
}
