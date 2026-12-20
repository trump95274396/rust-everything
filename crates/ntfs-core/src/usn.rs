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
    HardLinkChanged { file_ref: FileRef },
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
        return Err(NtfsError::InvalidUsnRecord(
            "buffer shorter than 8-byte cursor",
        ));
    }

    let next_cursor = i64::from_le_bytes(buf[0..8].try_into().unwrap());
    let mut records = Vec::new();
    let mut pos = 8usize;

    while pos + 8 <= buf.len() {
        let rec_len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        if rec_len == 0 {
            break;
        }
        let rec_end = pos
            .checked_add(rec_len)
            .ok_or(NtfsError::InvalidUsnRecord("USN record length overflow"))?;
        if rec_len < 8 || rec_end > buf.len() {
            return Err(NtfsError::InvalidUsnRecord("truncated USN record"));
        }

        let major = u16::from_le_bytes(buf[pos + 4..pos + 6].try_into().unwrap());
        let slice = &buf[pos..rec_end];

        match major {
            2 => {
                if slice.len() < 60 {
                    return Err(NtfsError::InvalidUsnRecord(
                        "USN_RECORD_V2 shorter than 60 bytes",
                    ));
                }
                let file_ref = FileRef(u64::from_le_bytes(slice[0x08..0x10].try_into().unwrap()));
                let parent_ref = FileRef(u64::from_le_bytes(slice[0x10..0x18].try_into().unwrap()));
                let usn = i64::from_le_bytes(slice[0x18..0x20].try_into().unwrap());
                let timestamp = i64::from_le_bytes(slice[0x20..0x28].try_into().unwrap());
                let reason = u32::from_le_bytes(slice[0x28..0x2C].try_into().unwrap());
                let file_attributes = u32::from_le_bytes(slice[0x34..0x38].try_into().unwrap());
                let name_len = u16::from_le_bytes(slice[0x38..0x3A].try_into().unwrap()) as usize;
                let name_off = u16::from_le_bytes(slice[0x3A..0x3C].try_into().unwrap()) as usize;
                if name_off < 60 {
                    return Err(NtfsError::InvalidUsnRecord("V2 name offset inside header"));
                }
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
                    return Err(NtfsError::InvalidUsnRecord(
                        "USN_RECORD_V3 shorter than 76 bytes",
                    ));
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
                if name_off < 76 {
                    return Err(NtfsError::InvalidUsnRecord("V3 name offset inside header"));
                }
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

        pos = rec_end;
    }

    Ok((next_cursor, records))
}

/// Stateful normalizer that pairs `RENAME_OLD_NAME` -> `RENAME_NEW_NAME` across
/// consecutive USN read batches and properly handles combined reason bitmasks.
#[derive(Debug, Default, Clone)]
pub struct UsnNormalizer {
    pending_old_names: std::collections::HashMap<FileRef, (FileRef, String)>,
}

impl UsnNormalizer {
    const MAX_PENDING_OLD_NAMES: usize = 16_384;

    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_renames_len(&self) -> usize {
        self.pending_old_names.len()
    }

    pub fn clear_pending(&mut self) {
        self.pending_old_names.clear();
    }

    /// Normalizes a batch of sequential `UsnRecord`s while preserving unpaired
    /// `RENAME_OLD_NAME` state for subsequent batches.
    pub fn normalize_batch(&mut self, records: &[UsnRecord]) -> Vec<UsnChange> {
        let mut changes = Vec::with_capacity(records.len());

        for rec in records {
            let r = rec.reason;
            let is_meta_mod = (r
                & (reason::DATA_OVERWRITE
                    | reason::DATA_EXTEND
                    | reason::DATA_TRUNCATION
                    | reason::BASIC_INFO_CHANGE))
                != 0;
            let has_close = (r & reason::CLOSE) != 0;

            // Hard link additions/removals need an authoritative MFT record sync.
            if (r & reason::HARD_LINK_CHANGE) != 0 {
                self.pending_old_names.remove(&rec.file_ref);
                changes.push(UsnChange::HardLinkChanged {
                    file_ref: rec.file_ref,
                });
                continue;
            }

            // Deletion MUST be checked before RENAME_* / FILE_CREATE so combined masks like
            // `RENAME_NEW_NAME | FILE_DELETE` never emit a ghost Rename without Delete.
            if (r & reason::FILE_DELETE) != 0 {
                if let Some((old_parent, old_name)) = self.pending_old_names.remove(&rec.file_ref)
                    && (old_parent != rec.parent_ref || old_name != rec.name)
                {
                    changes.push(UsnChange::Delete {
                        file_ref: rec.file_ref,
                        parent_ref: old_parent,
                        name: old_name,
                    });
                }
                changes.push(UsnChange::Delete {
                    file_ref: rec.file_ref,
                    parent_ref: rec.parent_ref,
                    name: rec.name.clone(),
                });
                continue;
            }

            // Record RENAME_OLD_NAME so a matching RENAME_NEW_NAME (even in a later batch) pairs up.
            if (r & reason::RENAME_OLD_NAME) != 0 && (r & reason::RENAME_NEW_NAME) == 0 {
                if self.pending_old_names.len() >= Self::MAX_PENDING_OLD_NAMES {
                    self.pending_old_names.clear();
                }
                self.pending_old_names
                    .insert(rec.file_ref, (rec.parent_ref, rec.name.clone()));
                continue;
            }

            if (r & reason::RENAME_NEW_NAME) != 0 {
                let old = self.pending_old_names.remove(&rec.file_ref);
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
                if is_meta_mod && has_close {
                    changes.push(UsnChange::MetadataChanged {
                        file_ref: rec.file_ref,
                        parent_ref: rec.parent_ref,
                        name: rec.name.clone(),
                        is_dir: rec.is_dir(),
                        file_attributes: rec.file_attributes,
                        timestamp: rec.timestamp,
                    });
                }
                continue;
            }

            // Creation (may co-occur with DATA_EXTEND | CLOSE on single-handle write + close).
            if (r & reason::FILE_CREATE) != 0 {
                changes.push(UsnChange::Create {
                    file_ref: rec.file_ref,
                    parent_ref: rec.parent_ref,
                    name: rec.name.clone(),
                    is_dir: rec.is_dir(),
                    file_attributes: rec.file_attributes,
                    timestamp: rec.timestamp,
                });
                if is_meta_mod && has_close {
                    changes.push(UsnChange::MetadataChanged {
                        file_ref: rec.file_ref,
                        parent_ref: rec.parent_ref,
                        name: rec.name.clone(),
                        is_dir: rec.is_dir(),
                        file_attributes: rec.file_attributes,
                        timestamp: rec.timestamp,
                    });
                }
                continue;
            }

            // Data or basic info modifications: emit on CLOSE to avoid write storms.
            if is_meta_mod && has_close {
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
}

/// Converts a single batch of raw `UsnRecord`s into normalized, paired `UsnChange` operations.
///
/// For streaming multi-batch watchers where `RENAME_OLD_NAME` and `RENAME_NEW_NAME` may span
/// separate read buffers, prefer persisting a [`UsnNormalizer`] across batches.
pub fn normalize_usn_records(records: &[UsnRecord]) -> Vec<UsnChange> {
    UsnNormalizer::new().normalize_batch(records)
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

    #[test]
    fn test_normalize_combined_reasons_and_cross_batch_renames() {
        let root = FileRef::new(MFT_RECORD_ROOT, 5);
        let dir2 = FileRef::new(200, 1);
        let f1 = FileRef::new(501, 1);
        let f2 = FileRef::new(502, 1);
        let f3 = FileRef::new(503, 1);

        let mut normalizer = UsnNormalizer::new();

        // Batch 1:
        // - f1 created, written, and closed in one USN record -> Create + MetadataChanged
        // - f2 renamed and deleted in same record -> Delete only (no ghost Rename)
        // - f3 RENAME_OLD_NAME at end of batch 1 (paired in batch 2)
        let batch1 = vec![
            UsnRecord {
                file_ref: f1,
                parent_ref: root,
                usn: 10,
                timestamp: 1000,
                reason: reason::FILE_CREATE | reason::DATA_EXTEND | reason::CLOSE,
                file_attributes: FILE_ATTR_ARCHIVE,
                name: "written.bin".into(),
            },
            UsnRecord {
                file_ref: f2,
                parent_ref: root,
                usn: 20,
                timestamp: 2000,
                reason: reason::RENAME_NEW_NAME | reason::FILE_DELETE | reason::CLOSE,
                file_attributes: FILE_ATTR_ARCHIVE,
                name: "gone.tmp".into(),
            },
            UsnRecord {
                file_ref: f3,
                parent_ref: root,
                usn: 30,
                timestamp: 3000,
                reason: reason::RENAME_OLD_NAME,
                file_attributes: FILE_ATTR_ARCHIVE,
                name: "old_split.txt".into(),
            },
        ];

        let c1 = normalizer.normalize_batch(&batch1);
        assert_eq!(c1.len(), 3);
        assert!(matches!(&c1[0], UsnChange::Create { name, .. } if name == "written.bin"));
        assert!(matches!(&c1[1], UsnChange::MetadataChanged { name, .. } if name == "written.bin"));
        assert!(matches!(&c1[2], UsnChange::Delete { name, .. } if name == "gone.tmp"));
        assert_eq!(normalizer.pending_renames_len(), 1);

        // Batch 2: f3 RENAME_NEW_NAME | DATA_EXTEND | CLOSE -> paired Rename + MetadataChanged
        let batch2 = vec![UsnRecord {
            file_ref: f3,
            parent_ref: dir2,
            usn: 40,
            timestamp: 4000,
            reason: reason::RENAME_NEW_NAME | reason::DATA_EXTEND | reason::CLOSE,
            file_attributes: FILE_ATTR_ARCHIVE,
            name: "new_split.txt".into(),
        }];
        let c2 = normalizer.normalize_batch(&batch2);
        assert_eq!(c2.len(), 2);
        assert!(matches!(
            &c2[0],
            UsnChange::Rename {
                old_parent_ref: Some(op),
                old_name: Some(on),
                new_parent_ref,
                new_name,
                ..
            } if *op == root && on == "old_split.txt" && *new_parent_ref == dir2 && new_name == "new_split.txt"
        ));
        assert!(
            matches!(&c2[1], UsnChange::MetadataChanged { name, .. } if name == "new_split.txt")
        );
        assert_eq!(normalizer.pending_renames_len(), 0);
    }

    #[test]
    fn test_parse_usn_buffer_rejects_header_overlap_and_overflow() {
        let root = FileRef::new(MFT_RECORD_ROOT, 5);
        let file = FileRef::new(100, 1);

        // V2 with name_off = 58 (< 60)
        let mut buf = Vec::new();
        buf.extend_from_slice(&123i64.to_le_bytes());
        push_usn_v2(
            &mut buf,
            file,
            root,
            1,
            1,
            reason::FILE_CREATE,
            FILE_ATTR_ARCHIVE,
            "a.txt",
        );
        buf[8 + 0x3A..8 + 0x3C].copy_from_slice(&58u16.to_le_bytes());
        assert!(parse_usn_buffer(&buf).is_err());

        // V3 with name_off = 72 (< 76)
        let mut v3 = vec![0u8; 8 + 88];
        v3[8..12].copy_from_slice(&88u32.to_le_bytes());
        v3[12..14].copy_from_slice(&3u16.to_le_bytes());
        v3[8 + 0x48..8 + 0x4A].copy_from_slice(&4u16.to_le_bytes());
        v3[8 + 0x4A..8 + 0x4C].copy_from_slice(&72u16.to_le_bytes());
        assert!(parse_usn_buffer(&v3).is_err());

        // rec_len overflow
        let mut ov = vec![0u8; 24];
        ov[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(parse_usn_buffer(&ov).is_err());
    }
}
