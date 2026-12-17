use crate::error::{NtfsError, Result};
use crate::mft::{FILE_ATTR_DIRECTORY, FileRef, decode_utf16le};

/// Windows USN_REASON_* bitflags.
pub mod reason {
    pub const DATA_OVERWRITE: u32 = 0x0000_0001;
    pub const DATA_EXTEND: u32 = 0x0000_0002;
    pub const DATA_TRUNCATION: u32 = 0x0000_0004;
    pub const NAMED_DATA_OVERWRITE: u32 = 0x0000_0010;
    pub const NAMED_DATA_EXTEND: u32 = 0x0000_0020;
    pub const NAMED_DATA_TRUNCATION: u32 = 0x0000_0040;
    pub const FILE_CREATE: u32 = 0x0000_0100;
    pub const FILE_DELETE: u32 = 0x0000_0200;
    pub const EA_CHANGE: u32 = 0x0000_0400;
    pub const SECURITY_CHANGE: u32 = 0x0000_0800;
    pub const RENAME_OLD_NAME: u32 = 0x0000_1000;
    pub const RENAME_NEW_NAME: u32 = 0x0000_2000;
    pub const INDEXABLE_CHANGE: u32 = 0x0000_4000;
    pub const BASIC_INFO_CHANGE: u32 = 0x0000_8000;
    pub const HARD_LINK_CHANGE: u32 = 0x0001_0000;
    pub const COMPRESSION_CHANGE: u32 = 0x0002_0000;
    pub const ENCRYPTION_CHANGE: u32 = 0x0004_0000;
    pub const OBJECT_ID_CHANGE: u32 = 0x0008_0000;
    pub const REPARSE_POINT_CHANGE: u32 = 0x0010_0000;
    pub const STREAM_CHANGE: u32 = 0x0020_0000;
    pub const CLOSE: u32 = 0x8000_0000;

    /// Default mask we subscribe to in `FSCTL_READ_USN_JOURNAL`.
    pub const DEFAULT_WATCH_MASK: u32 = FILE_CREATE
        | FILE_DELETE
        | RENAME_OLD_NAME
        | RENAME_NEW_NAME
        | HARD_LINK_CHANGE
        | DATA_OVERWRITE
        | DATA_EXTEND
        | DATA_TRUNCATION
        | BASIC_INFO_CHANGE
        | CLOSE;
}

/// Decoded single USN_RECORD_V2 or USN_RECORD_V3 item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsnRecord {
    pub file_ref: FileRef,
    pub parent_ref: FileRef,
    pub usn: i64,
    pub timestamp: i64,
    pub reason: u32,
    pub file_attributes: u32,
    pub name: String,
}

impl UsnRecord {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.file_attributes & FILE_ATTR_DIRECTORY) != 0
    }
}

/// High-level semantic change event produced by normalizing raw USN records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsnChange {
    /// A file or directory was created (or first seen via USN).
    Create {
        file_ref: FileRef,
        parent_ref: FileRef,
        name: String,
        is_dir: bool,
        file_attributes: u32,
        timestamp: i64,
    },
    /// A file or directory was deleted.
    Delete {
        file_ref: FileRef,
        parent_ref: FileRef,
        name: String,
    },
    /// A file or directory was renamed and/or moved across parent directories.
    Rename {
        file_ref: FileRef,
        old_parent_ref: Option<FileRef>,
        old_name: Option<String>,
        new_parent_ref: FileRef,
        new_name: String,
        is_dir: bool,
        file_attributes: u32,
        timestamp: i64,
    },
    /// Hard links on `file_ref` changed; caller should re-read MFT record via `FSCTL_GET_NTFS_FILE_RECORD`.
    HardLinkChanged {
        file_ref: FileRef,
    },
    /// Data or basic metadata changed (emitted on CLOSE to avoid write storms).
    MetadataChanged {
        file_ref: FileRef,
        parent_ref: FileRef,
        name: String,
        is_dir: bool,
        file_attributes: u32,
        timestamp: i64,
    },
}

/// Decodes a raw buffer returned by `FSCTL_READ_USN_JOURNAL` or `FSCTL_ENUM_USN_DATA`.
///
/// The first 8 bytes of the buffer are always the next cursor (`next_usn: i64` or `next_frn: u64`),
/// followed by zero or more variable-length `USN_RECORD_V2` / `USN_RECORD_V3` structures.
pub fn parse_usn_buffer(buf: &[u8]) -> Result<(i64, Vec<UsnRecord>)> {
    if buf.len() < 8 {
        return Err(NtfsError::InvalidUsnRecord("buffer shorter than 8-byte cursor"));
    }

    let next_cursor = i64::from_le_bytes(buf[0..8].try_into().unwrap());
    let mut records = Vec::new();
    let mut pos = 8usize;

    while pos + 8 <= buf.len() {
        let rec_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        if rec_len == 0 {
            break;
        }
        if rec_len < 8 || pos + rec_len > buf.len() {
            return Err(NtfsError::InvalidUsnRecord("truncated USN record"));
        }

        let major = u16::from_le_bytes(buf[pos + 4..pos + 6].try_into().unwrap());
        let slice = &buf[pos..pos + rec_len];

        match major {
            2 => {
                if slice.len() < 60 {
                    return Err(NtfsError::InvalidUsnRecord("USN_RECORD_V2 shorter than 60 bytes"));
                }
                let file_ref = FileRef(u64::from_le_bytes(slice[0x08..0x10].try_into().unwrap()));
                let parent_ref = FileRef(u64::from_le_bytes(slice[0x10..0x18].try_into().unwrap()));
                let usn = i64::from_le_bytes(slice[0x18..0x20].try_into().unwrap());
                let timestamp = i64::from_le_bytes(slice[0x20..0x28].try_into().unwrap());
                let reason = u32::from_le_bytes(slice[0x28..0x2C].try_into().unwrap());
                let file_attributes = u32::from_le_bytes(slice[0x34..0x38].try_into().unwrap());
                let name_len = u16::from_le_bytes(slice[0x38..0x3A].try_into().unwrap()) as usize;
                let name_off = u16::from_le_bytes(slice[0x3A..0x3C].try_into().unwrap()) as usize;
                let name_end = name_off
                    .checked_add(name_len)
                    .ok_or(NtfsError::InvalidUsnRecord("V2 name offset overflow"))?;
                if name_end > slice.len() {
                    return Err(NtfsError::InvalidUsnRecord("V2 name exceeds record bounds"));
                }
                let name = decode_utf16le(&slice[name_off..name_end]);
                records.push(UsnRecord {
                    file_ref,
                    parent_ref,
                    usn,
                    timestamp,
                    reason,
                    file_attributes,
                    name,
                });
            }
            3 => {
                if slice.len() < 76 {
                    return Err(NtfsError::InvalidUsnRecord("USN_RECORD_V3 shorter than 76 bytes"));
                }
                // Low 64 bits of 128-bit FILE_ID_128 match NTFS 64-bit FRN.
                let file_ref = FileRef(u64::from_le_bytes(slice[0x08..0x10].try_into().unwrap()));
                let parent_ref = FileRef(u64::from_le_bytes(slice[0x18..0x20].try_into().unwrap()));
                let usn = i64::from_le_bytes(slice[0x28..0x30].try_into().unwrap());
                let timestamp = i64::from_le_bytes(slice[0x30..0x38].try_into().unwrap());
                let reason = u32::from_le_bytes(slice[0x38..0x3C].try_into().unwrap());
                let file_attributes = u32::from_le_bytes(slice[0x44..0x48].try_into().unwrap());
                let name_len = u16::from_le_bytes(slice[0x48..0x4A].try_into().unwrap()) as usize;
                let name_off = u16::from_le_bytes(slice[0x4A..0x4C].try_into().unwrap()) as usize;
                let name_end = name_off
                    .checked_add(name_len)
                    .ok_or(NtfsError::InvalidUsnRecord("V3 name offset overflow"))?;
                if name_end > slice.len() {
                    return Err(NtfsError::InvalidUsnRecord("V3 name exceeds record bounds"));
                }
                let name = decode_utf16le(&slice[name_off..name_end]);
                records.push(UsnRecord {
                    file_ref,
                    parent_ref,
                    usn,
                    timestamp,
                    reason,
                    file_attributes,
                    name,
                });
            }
            _ => {
                // Skip unknown future USN record versions safely via `rec_len`.
            }
        }

        pos += rec_len;
    }

    Ok((next_cursor, records))
}

/// Converts a sequential stream of raw `UsnRecord`s into normalized, paired `UsnChange` operations.
///
/// Tracks `RENAME_OLD_NAME` -> `RENAME_NEW_NAME` pairs by `FileRef` across records in the batch.
pub fn normalize_usn_records(records: &[UsnRecord]) -> Vec<UsnChange> {
    use std::collections::HashMap;

    let mut pending_old_names: HashMap<FileRef, (FileRef, String)> = HashMap::new();
    let mut changes = Vec::with_capacity(records.len());

    for rec in records {
        let r = rec.reason;

        // Hard link additions/removals need an authoritative MFT record sync.
        if (r & reason::HARD_LINK_CHANGE) != 0 {
            changes.push(UsnChange::HardLinkChanged {
                file_ref: rec.file_ref,
            });
            continue;
        }

        // Pair RENAME_OLD_NAME with subsequent RENAME_NEW_NAME for the same FileRef.
        if (r & reason::RENAME_OLD_NAME) != 0 {
            pending_old_names.insert(rec.file_ref, (rec.parent_ref, rec.name.clone()));
            continue;
        }

        if (r & reason::RENAME_NEW_NAME) != 0 {
            let old = pending_old_names.remove(&rec.file_ref);
            let (old_parent_ref, old_name) = match old {
                Some((p, n)) => (Some(p), Some(n)),
                None => (None, None),
            };
            changes.push(UsnChange::Rename {
                file_ref: rec.file_ref,
                old_parent_ref,
                old_name,
                new_parent_ref: rec.parent_ref,
                new_name: rec.name.clone(),
                is_dir: rec.is_dir(),
                file_attributes: rec.file_attributes,
                timestamp: rec.timestamp,
            });
            continue;
        }

        // Deletion (prefer CLOSE or explicit FILE_DELETE).
        if (r & reason::FILE_DELETE) != 0 {
            // If created and deleted before CLOSE in same record, still emit Delete (idempotent).
            changes.push(UsnChange::Delete {
                file_ref: rec.file_ref,
                parent_ref: rec.parent_ref,
                name: rec.name.clone(),
            });
            continue;
        }

        // Creation.
        if (r & reason::FILE_CREATE) != 0 {
            changes.push(UsnChange::Create {
                file_ref: rec.file_ref,
                parent_ref: rec.parent_ref,
                name: rec.name.clone(),
                is_dir: rec.is_dir(),
                file_attributes: rec.file_attributes,
                timestamp: rec.timestamp,
            });
            continue;
        }

        // Data or basic info modifications: emit on CLOSE to avoid write storms.
        let is_meta_mod = (r
            & (reason::DATA_OVERWRITE
                | reason::DATA_EXTEND
                | reason::DATA_TRUNCATION
                | reason::BASIC_INFO_CHANGE))
            != 0;
        if is_meta_mod && (r & reason::CLOSE) != 0 {
            changes.push(UsnChange::MetadataChanged {
                file_ref: rec.file_ref,
                parent_ref: rec.parent_ref,
                name: rec.name.clone(),
                is_dir: rec.is_dir(),
                file_attributes: rec.file_attributes,
                timestamp: rec.timestamp,
            });
        }
    }

    changes
}

#[cfg(test)]
pub mod test_helpers {
    use super::*;

    /// Appends a binary `USN_RECORD_V2` entry into `buf` (aligned to 8 bytes).
    #[allow(clippy::too_many_arguments)]
    pub fn push_usn_v2(
        buf: &mut Vec<u8>,
        file_ref: FileRef,
        parent_ref: FileRef,
        usn: i64,
        timestamp: i64,
        reason_flags: u32,
        file_attributes: u32,
        name: &str,
    ) {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let name_byte_len = utf16.len() * 2;
        let rec_len = (60 + name_byte_len + 7) & !7;
        let start = buf.len();
        buf.resize(start + rec_len, 0);

        buf[start..start + 4].copy_from_slice(&(rec_len as u32).to_le_bytes());
        buf[start + 4..start + 6].copy_from_slice(&2u16.to_le_bytes());
        buf[start + 6..start + 8].copy_from_slice(&0u16.to_le_bytes());
        buf[start + 0x08..start + 0x10].copy_from_slice(&file_ref.raw().to_le_bytes());
        buf[start + 0x10..start + 0x18].copy_from_slice(&parent_ref.raw().to_le_bytes());
        buf[start + 0x18..start + 0x20].copy_from_slice(&usn.to_le_bytes());
        buf[start + 0x20..start + 0x28].copy_from_slice(&timestamp.to_le_bytes());
        buf[start + 0x28..start + 0x2C].copy_from_slice(&reason_flags.to_le_bytes());
        buf[start + 0x34..start + 0x38].copy_from_slice(&file_attributes.to_le_bytes());
        buf[start + 0x38..start + 0x3A].copy_from_slice(&(name_byte_len as u16).to_le_bytes());
        buf[start + 0x3A..start + 0x3C].copy_from_slice(&60u16.to_le_bytes());

        for (i, cu) in utf16.iter().enumerate() {
            buf[start + 60 + i * 2..start + 62 + i * 2].copy_from_slice(&cu.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::push_usn_v2;
    use super::*;
    use crate::mft::{FILE_ATTR_ARCHIVE, MFT_RECORD_ROOT};

    #[test]
    fn test_parse_usn_v2_and_normalize_rename_pair() {
        let root = FileRef::new(MFT_RECORD_ROOT, 5);
        let dir2 = FileRef::new(200, 1);
        let file = FileRef::new(500, 4);

        let mut buf = Vec::new();
        buf.extend_from_slice(&999_999i64.to_le_bytes());
        push_usn_v2(
            &mut buf,
            file,
            root,
            100,
            5000,
            reason::FILE_CREATE | reason::CLOSE,
            FILE_ATTR_ARCHIVE,
            "draft.md",
        );
        push_usn_v2(
            &mut buf,
            file,
            root,
            200,
            6000,
            reason::RENAME_OLD_NAME,
            FILE_ATTR_ARCHIVE,
            "draft.md",
        );
        push_usn_v2(
            &mut buf,
            file,
            dir2,
            300,
            6000,
            reason::RENAME_NEW_NAME | reason::CLOSE,
            FILE_ATTR_ARCHIVE,
            "最终稿.md",
        );

        let (next_usn, recs) = parse_usn_buffer(&buf).unwrap();
        assert_eq!(next_usn, 999_999);
        assert_eq!(recs.len(), 3);

        let changes = normalize_usn_records(&recs);
        assert_eq!(changes.len(), 2);
        assert!(matches!(&changes[0], UsnChange::Create { name, .. } if name == "draft.md"));
        assert!(matches!(
            &changes[1],
            UsnChange::Rename {
                old_parent_ref: Some(op),
                old_name: Some(on),
                new_parent_ref,
                new_name,
                ..
            } if *op == root && on == "draft.md" && *new_parent_ref == dir2 && new_name == "最终稿.md"
        ));
    }
}
