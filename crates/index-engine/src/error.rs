use thiserror::Error;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("invalid snapshot format: {0}")]
    InvalidSnapshot(&'static str),

    #[error("unsupported snapshot version {found} (expected {expected})")]
    UnsupportedVersion { found: u32, expected: u32 },

    #[error("snapshot checksum mismatch (expected {expected:#010x}, actual {actual:#010x})")]
    ChecksumMismatch { expected: u32, actual: u32 },

    #[error("name arena capacity exceeded (4 GiB limit)")]
    ArenaFull,

    #[error("NTFS error: {0}")]
    Ntfs(#[from] ntfs_core::NtfsError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, EngineError>;
