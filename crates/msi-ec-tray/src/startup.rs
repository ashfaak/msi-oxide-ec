//! Zero-admin per-user Windows startup registration (`HKCU\...\Run`).

use std::path::Path;

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const VALUE_NAME: &str = "OxideEC";

/// Formats the startup command with quotes around the executable path and `--minimized`.
pub fn format_startup_command(exe_path: &Path) -> String {
    format!("\"{}\" --minimized", exe_path.display())
}

#[cfg(windows)]
pub fn is_startup_enabled() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    };

    let subkey = HSTRING::from(RUN_KEY);
    let val_name = HSTRING::from(VALUE_NAME);
    let mut hkey = HKEY::default();

    // SAFETY: Standard Win32 registry read on HKCU\Software\Microsoft\Windows\CurrentVersion\Run.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, &subkey, Some(0), KEY_READ, &mut hkey) != ERROR_SUCCESS
        {
            return false;
        }
        let status = RegQueryValueExW(hkey, &val_name, None, None, None, None);
        let _ = RegCloseKey(hkey);
        status == ERROR_SUCCESS
    }
}

#[cfg(not(windows))]
pub fn is_startup_enabled() -> bool {
    false
}

#[cfg(windows)]
pub fn set_startup_enabled(enabled: bool) -> Result<String, String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };

    let subkey = HSTRING::from(RUN_KEY);
    let val_name = HSTRING::from(VALUE_NAME);
    let mut hkey = HKEY::default();

    // SAFETY: Standard Win32 per-user registry write on HKCU\...\Run; hkey is closed before returning.
    unsafe {
        let open_err = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &subkey,
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        );
        if open_err != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW failed with code {}", open_err.0));
        }

        let res = if enabled {
            match std::env::current_exe() {
                Ok(exe) => {
                    let cmd = format_startup_command(&exe);
                    let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
                    let mut bytes = Vec::with_capacity(wide.len() * 2);
                    for u in wide {
                        bytes.extend_from_slice(&u.to_le_bytes());
                    }
                    let set_err = RegSetValueExW(hkey, &val_name, Some(0), REG_SZ, Some(&bytes));
                    if set_err == ERROR_SUCCESS {
                        Ok("Start with Windows enabled (starts minimized to tray).".to_owned())
                    } else {
                        Err(format!("RegSetValueExW failed with code {}", set_err.0))
                    }
                }
                Err(e) => Err(format!("could not resolve current executable path: {e}")),
            }
        } else {
            let del_err = RegDeleteValueW(hkey, &val_name);
            if del_err == ERROR_SUCCESS || del_err == ERROR_FILE_NOT_FOUND {
                Ok("Start with Windows disabled.".to_owned())
            } else {
                Err(format!("RegDeleteValueW failed with code {}", del_err.0))
            }
        };

        let _ = RegCloseKey(hkey);
        res
    }
}

#[cfg(not(windows))]
pub fn set_startup_enabled(_enabled: bool) -> Result<String, String> {
    Err("Windows startup registration is only supported on Windows".to_owned())
}

#[cfg(windows)]
pub fn system_prefers_light_theme() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD,
    };

    let subkey = HSTRING::from(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let val_name = HSTRING::from("AppsUseLightTheme");
    let mut hkey = HKEY::default();

    // SAFETY: Standard Win32 registry read on HKCU Personalize\AppsUseLightTheme.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, &subkey, Some(0), KEY_READ, &mut hkey) != ERROR_SUCCESS
        {
            return false;
        }
        let mut data = 0u32;
        let mut data_size = std::mem::size_of::<u32>() as u32;
        let mut reg_type = REG_DWORD;
        let status = RegQueryValueExW(
            hkey,
            &val_name,
            None,
            Some(&mut reg_type),
            Some((&mut data as *mut u32).cast()),
            Some(&mut data_size),
        );
        let _ = RegCloseKey(hkey);
        status == ERROR_SUCCESS && data == 1
    }
}

#[cfg(not(windows))]
pub fn system_prefers_light_theme() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn format_startup_command_quotes_spaces_and_appends_minimized() {
        let p = PathBuf::from(r"C:\Program Files\msi-oxide-ec\msi-ec-tray.exe");
        assert_eq!(
            format_startup_command(&p),
            r#""C:\Program Files\msi-oxide-ec\msi-ec-tray.exe" --minimized"#
        );
    }

    #[test]
    fn is_startup_enabled_and_theme_do_not_panic() {
        let _ = is_startup_enabled();
        let _ = system_prefers_light_theme();
    }
}
