//! Lightweight user-session sensors (foreground process, mic capture, local hour).
//!
//! All sensors run in the unprivileged interactive desktop session without
//! requiring administrator rights or kernel drivers.

use crate::rules::SessionContext;

/// Samples the current user session context. Never panics; unavailable sensors
/// degrade to `None` / `false`.
pub fn sample_session_context() -> SessionContext {
    SessionContext {
        foreground_exe: foreground_exe(),
        mic_active: is_mic_active(),
        local_hour: local_hour(),
    }
}

#[cfg(windows)]
pub fn local_hour() -> u8 {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: `GetLocalTime` returns a plain `SYSTEMTIME` value.
    let st = unsafe { GetLocalTime() };
    (st.wHour as u8).min(23)
}

#[cfg(not(windows))]
pub fn local_hour() -> u8 {
    12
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensors_do_not_panic() {
        let hour = local_hour();
        assert!(hour <= 23);
        let ctx = sample_session_context();
        assert!(ctx.local_hour <= 23);
    }
}
