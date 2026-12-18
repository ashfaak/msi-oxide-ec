//! Lightweight user-session sensors (foreground process, mic capture, local hour).
//!
//! All sensors run in the unprivileged interactive desktop session without
//! requiring administrator rights or kernel drivers.

use crate::rules::SessionContext;

/// Samples the current user session context. Never panics; unavailable sensors
/// degrade to `None` / `false`.
#[allow(dead_code)]
pub fn sample_session_context() -> SessionContext {
    sample_session_context_with(true)
}

/// Samples the current user session context, optionally skipping the
/// CoreAudio/COM microphone check when mic detection is disabled.
pub fn sample_session_context_with(check_mic: bool) -> SessionContext {
    SessionContext {
        foreground_exe: foreground_exe(),
        mic_active: if check_mic { is_mic_active() } else { false },
        local_hour: local_hour(),
    }
}

#[cfg(windows)]
pub fn local_time_hm() -> (u8, u8) {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: `GetLocalTime` returns a plain `SYSTEMTIME` value.
    let st = unsafe { GetLocalTime() };
    ((st.wHour as u8).min(23), (st.wMinute as u8).min(59))
}

#[cfg(not(windows))]
pub fn local_time_hm() -> (u8, u8) {
    (12, 0)
}

pub fn local_hour() -> u8 {
    local_time_hm().0
}

/// Formats the local `HH:MM` clock time when an override expires.
pub fn format_end_clock(now_hm: (u8, u8), remaining_secs: u64) -> String {
    let add_mins = remaining_secs.div_ceil(60);
    let total_mins = (u64::from(now_hm.0) * 60 + u64::from(now_hm.1) + add_mins) % (24 * 60);
    format!("{:02}:{:02}", total_mins / 60, total_mins % 60)
}

#[cfg(windows)]
pub fn foreground_exe() -> Option<String> {
    use std::path::Path;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    // SAFETY: Win32 handle/PID queries; null/zero results are checked before use.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return None;
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            proc_handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(proc_handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned)
    }
}

#[cfg(not(windows))]
pub fn foreground_exe() -> Option<String> {
    None
}

#[cfg(windows)]
pub fn is_mic_active() -> bool {
    use windows::Win32::Media::Audio::{
        eCapture, eCommunications, eConsole, AudioSessionStateActive, IAudioSessionManager2,
        IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };

    // SAFETY: COM apartment initialization and Core Audio endpoint enumeration.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let should_uninit = hr.is_ok();

        let active = (|| -> windows::core::Result<bool> {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eCapture, eCommunications)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))?;
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
            let sessions = manager.GetSessionEnumerator()?;
            let count = sessions.GetCount()?;
            for idx in 0..count {
                if let Ok(ctrl) = sessions.GetSession(idx) {
                    if let Ok(state) = ctrl.GetState() {
                        if state == AudioSessionStateActive {
                            return Ok(true);
                        }
                    }
                }
            }
            Ok(false)
        })()
        .unwrap_or(false);

        if should_uninit {
            CoUninitialize();
        }
        active
    }
}

#[cfg(not(windows))]
pub fn is_mic_active() -> bool {
    false
}

#[cfg(windows)]
pub fn list_running_gui_apps() -> Vec<String> {
    use std::collections::BTreeMap;
    use std::path::Path;
    use windows::core::{BOOL, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
    };

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to our local `BTreeMap<String, String>` for the duration of EnumWindows.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return BOOL(1);
            }
            let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return BOOL(1);
            };
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(proc_handle);
            if ok && len > 0 {
                let full = String::from_utf16_lossy(&buf[..len as usize]);
                if let Some(name) = Path::new(&full).file_name().and_then(|n| n.to_str()) {
                    let lower = name.to_ascii_lowercase();
                    if lower != "msi-ec-tray.exe" {
                        let map = &mut *(lparam.0 as *mut BTreeMap<String, String>);
                        map.entry(lower).or_insert_with(|| name.to_owned());
                    }
                }
            }
            BOOL(1)
        }
    }

    let mut map: BTreeMap<String, String> = BTreeMap::new();
    // SAFETY: `map` outlives the synchronous EnumWindows call on this thread.
    unsafe {
        let _ = EnumWindows(
            Some(enum_cb),
            LPARAM((&mut map as *mut BTreeMap<String, String>) as isize),
        );
    }
    map.into_values().collect()
}

#[cfg(not(windows))]
pub fn list_running_gui_apps() -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensors_do_not_panic() {
        let hour = local_hour();
        assert!(hour <= 23);
        let ctx = sample_session_context();
        assert!(ctx.local_hour <= 23);
        let ctx_no_mic = sample_session_context_with(false);
        assert!(!ctx_no_mic.mic_active);
        assert!(ctx_no_mic.local_hour <= 23);
        let _ = list_running_gui_apps();
    }

    #[test]
    fn format_end_clock_handles_normal_and_midnight_wrap() {
        assert_eq!(format_end_clock((14, 5), 1800), "14:35");
        assert_eq!(format_end_clock((23, 45), 1800), "00:15");
    }
}
