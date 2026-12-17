//! Platform-independent encoding/decoding of the `root\WMI` → `MSI_ACPI`
//! 32-byte `Package_32` buffers, verified empirically in Phase 0.
//!
//! * Request (`Get_Data` / `Set_Data`): `[reg, val, 0, 0, …]` (32 bytes).
//! * Reply: `bytes[0] == 0x01` on success.
//!   * `Get_Data`: `bytes[1]` is the register value.
//!   * `Get_EC`: `bytes[2..]` is a NUL-terminated ASCII firmware string.
//!
//! Kept free of any Windows types so it is unit-tested on every platform.

use crate::error::{EcError, Result};

/// Size of `Package_32.Bytes`.
pub const PACKAGE_LEN: usize = 32;

/// Status byte the firmware writes into `bytes[0]` on success.
pub const ACPI_STATUS_OK: u8 = 0x01;

/// Builds a `Package_32` request buffer.
pub fn request(reg: u8, val: u8) -> [u8; PACKAGE_LEN] {
    let mut b = [0u8; PACKAGE_LEN];
    b[0] = reg;
    b[1] = val;
    b
}

fn check_status(method: &'static str, bytes: &[u8], min_len: usize) -> Result<()> {
    if bytes.len() < min_len {
        return Err(EcError::Backend(format!(
            "{method}: reply too short ({} bytes, need >= {min_len})",
            bytes.len()
        )));
    }
    if bytes[0] != ACPI_STATUS_OK {
        return Err(EcError::AcpiStatus {
            method,
            status: bytes[0],
        });
    }
    Ok(())
}

/// Decodes a `Get_EC` reply into the firmware version string.
pub fn parse_get_ec(bytes: &[u8]) -> Result<String> {
    check_status("Get_EC", bytes, 3)?;
    let tail = &bytes[2..];
    let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    let raw = &tail[..end];
    if raw.is_empty() {
        return Err(EcError::Backend("Get_EC: empty firmware string".into()));
    }
    if !raw.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        return Err(EcError::Backend(format!(
            "Get_EC: firmware string is not printable ASCII: {raw:02X?}"
        )));
    }
    // All bytes are ASCII, so this cannot fail.
    Ok(String::from_utf8_lossy(raw).trim().to_owned())
}

/// Decodes a `Get_Data` reply into the register value.
pub fn parse_get_data(bytes: &[u8]) -> Result<u8> {
    check_status("Get_Data", bytes, 2)?;
    Ok(bytes[1])
}

/// Validates a `Set_Data` reply.
pub fn parse_set_data(bytes: &[u8]) -> Result<()> {
    check_status("Set_Data", bytes, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ec_reply(fw: &str) -> Vec<u8> {
        let mut b = vec![0u8; PACKAGE_LEN];
        b[0] = 0x01;
        b[1] = 0x00;
        b[2..2 + fw.len()].copy_from_slice(fw.as_bytes());
        b
    }

    #[test]
    fn request_layout() {
        let r = request(0xD2, 0xC1);
        assert_eq!(r.len(), 32);
        assert_eq!(&r[..2], &[0xD2, 0xC1]);
        assert!(r[2..].iter().all(|&b| b == 0));
    }

    #[test]
    fn get_ec_extracts_firmware() {
        assert_eq!(
            parse_get_ec(&ec_reply("14C4EMS1.116")).unwrap(),
            "14C4EMS1.116"
        );
        // Unterminated (fills the whole buffer).
        let mut full = vec![0x01, 0x00];
        full.extend(std::iter::repeat_n(b'A', 30));
        assert_eq!(parse_get_ec(&full).unwrap().len(), 30);
    }

    #[test]
    fn get_ec_rejects_bad_replies() {
        let mut r = ec_reply("14C4EMS1.116");
        r[0] = 0x00;
        assert!(matches!(
            parse_get_ec(&r),
            Err(EcError::AcpiStatus {
                method: "Get_EC",
                status: 0
            })
        ));
        assert!(parse_get_ec(&ec_reply("")).is_err());
        assert!(parse_get_ec(&[0x01]).is_err());
        let mut junk = ec_reply("AB");
        junk[3] = 0xFF;
        assert!(parse_get_ec(&junk).is_err());
    }

    #[test]
    fn get_set_data() {
        let mut r = [0u8; PACKAGE_LEN];
        r[0] = 0x01;
        r[1] = 0x5A;
        assert_eq!(parse_get_data(&r).unwrap(), 0x5A);
        parse_set_data(&r).unwrap();
        r[0] = 0x02;
        assert!(matches!(
            parse_get_data(&r),
            Err(EcError::AcpiStatus { status: 2, .. })
        ));
        assert!(parse_set_data(&r).is_err());
        assert!(parse_get_data(&[0x01]).is_err());
        assert!(parse_set_data(&[]).is_err());
    }
}
