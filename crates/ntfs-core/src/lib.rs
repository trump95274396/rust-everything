pub mod error;
pub mod mft;
pub mod usn;
pub mod volume;

pub use error::{NtfsError, Result};
pub use mft::{
    ATTR_ATTRIBUTE_LIST, ATTR_DATA, ATTR_FILE_NAME, ATTR_STANDARD_INFORMATION, DataRun,
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FILE_ATTR_HIDDEN, FILE_ATTR_READONLY,
    FILE_ATTR_REPARSE_POINT, FILE_ATTR_SYSTEM, FileRef, MAX_ANCESTOR_DEPTH, MFT_FLAG_DIRECTORY,
    MFT_FLAG_IN_USE, MFT_RECORD_FIRST_USER, MFT_RECORD_MFT, MFT_RECORD_ROOT, MftAssembleOptions,
    MftEntry, NAMESPACE_DOS, NAMESPACE_POSIX, NAMESPACE_WIN32, NAMESPACE_WIN32_AND_DOS,
    ParseRecordOptions, ParsedMftRecord, assemble_mft_entries, assemble_single_file_entries,
    parse_data_runs, parse_mft_record_in_place,
};
pub use usn::{
    UsnChange, UsnNormalizer, UsnRecord, normalize_usn_records, parse_usn_buffer, reason,
};
pub use volume::{
    MftScanResult, MftScanStats, NtfsVolumeData, UsnCancelHandle, UsnJournalInfo, VolumeIdentity,
    enumerate_ntfs_volumes, normalize_drive_letter,
};

#[cfg(windows)]
pub use volume::NtfsVolume;
