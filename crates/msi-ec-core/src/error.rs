//! Error type for `msi-ec-core`.

use thiserror::Error;

pub type Result<T, E = EcError> = std::result::Result<T, E>;

#[derive(Debug, Error)]
pub enum EcError {
    /// Generic backend failure (I/O, WMI/COM error, worker thread gone, ...).
    #[error("EC backend error: {0}")]
    Backend(String),

    /// A COM/WMI call failed with an HRESULT.
    #[error("WMI error during {context}: {message} (HRESULT 0x{hresult:08X})")]
    Wmi {
        context: String,
        hresult: u32,
        message: String,
    },

    /// The ACPI method answered but reported failure (`bytes[0] != 0x01`).
    #[error("ACPI method {method} returned status 0x{status:02X} (expected 0x01)")]
    AcpiStatus { method: &'static str, status: u8 },

    /// A write was not confirmed by read-back, even after retrying.
    #[error(
        "verification failed for reg 0x{reg:02X}: expected 0x{expected:02X}, read back 0x{actual:02X} after {retries} retr(y/ies)"
    )]
    VerificationMismatch {
        reg: u8,
        expected: u8,
        actual: u8,
        retries: u8,
    },

    /// A register holds a value that the board profile cannot decode.
    #[error("register 0x{reg:02X} holds unknown {what} value 0x{value:02X}")]
    UnknownRegisterValue {
        reg: u8,
        value: u8,
        what: &'static str,
    },

    /// Firmware string does not match any prefix in the board profile.
    #[error("firmware {actual:?} does not match board {board} (expected prefixes {expected:?})")]
    FirmwareMismatch {
        board: String,
        expected: Vec<String>,
        actual: String,
    },

    /// The board profile does not describe this feature.
    #[error("{0} is not supported by this board profile")]
    Unsupported(&'static str),

    /// No board profile is driving the EC (daemon Standby Mode), e.g. the
    /// board is unsupported or an onboarding trial / draft auto-reverted.
    #[error("daemon is in Standby Mode: {0}")]
    StandbyMode(String),

    /// A caller-supplied value is outside the range the board allows.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("invalid fan curve: {0}")]
    InvalidCurve(String),

    #[error("invalid board profile: {0}")]
    InvalidBoard(String),

    /// Daemon configuration failed to parse or violates an invariant.
    #[error("invalid daemon config: {0}")]
    InvalidConfig(String),

    #[error("failed to parse board profile: {0}")]
    BoardParse(#[from] toml::de::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
