//! Board identity from WMI `ROOT\CIMV2`: `Win32_BaseBoard` (Manufacturer,
//! Product) and `Win32_ComputerSystem` (Manufacturer, Model).
//!
//! Runs on a short-lived dedicated MTA thread so it never disturbs the
//! caller's COM apartment. Every failure falls back to empty fields; the
//! probe then derives the board id from the EC firmware string.

use msi_ec_core::SmbiosInfo;
use tracing::{debug, info};
use windows::core::BSTR;
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemServices, WBEM_FLAG_FORWARD_ONLY, WBEM_FLAG_RETURN_IMMEDIATELY,
};

use crate::wmi_events::com;

const ENUM_TIMEOUT_MS: i32 = 5_000;

fn first_row(svc: &IWbemServices, query: &str) -> windows::core::Result<Option<IWbemClassObject>> {
    // SAFETY: valid BSTR arguments.
    let en = unsafe {
        svc.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from(query),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        )
    }?;
    com::blanket(&en)?;
    let mut objs: [Option<IWbemClassObject>; 1] = [None];
    let mut returned = 0u32;
    // SAFETY: one output slot and a valid count pointer.
    unsafe { en.Next(ENUM_TIMEOUT_MS, &mut objs, &mut returned) }.ok()?;
    Ok(objs[0].take().filter(|_| returned != 0))
}

fn query() -> windows::core::Result<SmbiosInfo> {
    let _com = com::init_mta()?;
    let svc = com::connect(r"ROOT\CIMV2")?;
    let mut info = SmbiosInfo::default();
    match first_row(&svc, "SELECT Manufacturer, Product FROM Win32_BaseBoard") {
        Ok(Some(row)) => {
            info.board_id = com::get_string(&row, "Product").unwrap_or_default();
            info.manufacturer = com::get_string(&row, "Manufacturer").unwrap_or_default();
        }
        Ok(None) => debug!("Win32_BaseBoard: no rows"),
        Err(e) => debug!("Win32_BaseBoard query failed: {e}"),
    }
    match first_row(&svc, "SELECT Manufacturer, Model FROM Win32_ComputerSystem") {
        Ok(Some(row)) => {
            info.model = com::get_string(&row, "Model").unwrap_or_default();
            if let Some(m) = com::get_string(&row, "Manufacturer").filter(|m| !m.trim().is_empty())
            {
                info.manufacturer = m;
            }
        }
        Ok(None) => debug!("Win32_ComputerSystem: no rows"),
        Err(e) => debug!("Win32_ComputerSystem query failed: {e}"),
    }
    drop(svc);
    info.manufacturer = info.manufacturer.trim().to_owned();
    info.model = info.model.trim().to_owned();
    info.board_id = info.board_id.trim().to_owned();
    Ok(info)
}

/// Reads SMBIOS identity, or empty fields if WMI is unavailable.
pub fn read_smbios() -> SmbiosInfo {
    let r = std::thread::Builder::new()
        .name("smbios-query".into())
        .spawn(query)
        .map_err(|e| e.to_string())
        .and_then(|t| {
            t.join()
                .map_err(|_| "SMBIOS query thread panicked".to_owned())
        })
        .and_then(|r| r.map_err(|e| e.to_string()));
    match r {
        Ok(i) => i,
        Err(e) => {
            info!("SMBIOS (Win32_BaseBoard / Win32_ComputerSystem) unavailable: {e}");
            SmbiosInfo::default()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn read_smbios_never_panics() {
        // Real WMI on the build machine; only checks the call is clean.
        let i = super::read_smbios();
        assert_eq!(i.board_id, i.board_id.trim());
    }
}
