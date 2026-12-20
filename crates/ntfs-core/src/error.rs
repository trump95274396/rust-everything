use thiserror::Error;

/// Errors produced by NTFS binary parsing and Windows volume I/O.
#[derive(Debug, Error)]
pub enum NtfsError {
    #[error("invalid MFT record header: {0}")]
    InvalidMftRecord(&'static str),

    #[error(
        "USA multi-sector fixup mismatch at sector {sector}: expected {expected:#06x}, found {actual:#06x}"
    )]
    FixupMismatch {
        sector: usize,
        expected: u16,
        actual: u16,
    },

    #[error("invalid NTFS data runs: {0}")]
    InvalidDataRuns(&'static str),

    #[error("invalid USN record: {0}")]
    InvalidUsnRecord(&'static str),

    #[error("volume '{volume}' is not NTFS (filesystem: {fs_name})")]
    NotNtfs { volume: String, fs_name: String },

    #[error(
        "access denied opening volume '{volume}'; run from an elevated (Administrator) terminal or Windows Service"
    )]
    AccessDenied { volume: String },

    #[error("USN journal is not active on volume '{volume}'")]
    JournalNotActive { volume: String },

    #[error(
        "USN journal was wrapped, deleted, or reset on volume '{volume}' (full $MFT rescan required)"
    )]
    JournalReset { volume: String },

    #[error("Win32 API '{op}' failed with error code {code} ({code:#010x}): {message}")]
    Win32 {
        op: &'static str,
        code: u32,
        message: String,
    },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, NtfsError>;
