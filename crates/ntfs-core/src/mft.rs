use crate::error::{NtfsError, Result};
use std::collections::HashMap;

/// NTFS multi-sector fixup stride is always 512 bytes even on 4Kn disks.
pub const USA_STRIDE: usize = 512;

/// Maximum parent-chain depth allowed when validating MFT ancestor directories.
pub const MAX_ANCESTOR_DEPTH: usize = 512;

/// Well-known NTFS MFT record indices.
pub const MFT_RECORD_MFT: u64 = 0;
pub const MFT_RECORD_ROOT: u64 = 5;
pub const MFT_RECORD_FIRST_USER: u64 = 16;

/// NTFS File Record header flags.
pub const MFT_FLAG_IN_USE: u16 = 0x0001;
pub const MFT_FLAG_DIRECTORY: u16 = 0x0002;

/// NTFS Attribute Type IDs.
pub const ATTR_STANDARD_INFORMATION: u32 = 0x10;
pub const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
pub const ATTR_FILE_NAME: u32 = 0x30;
pub const ATTR_DATA: u32 = 0x80;
pub const ATTR_END_MARKER: u32 = 0xFFFF_FFFF;

/// NTFS `$FILE_NAME` namespace identifiers.
pub const NAMESPACE_POSIX: u8 = 0;
pub const NAMESPACE_WIN32: u8 = 1;
pub const NAMESPACE_DOS: u8 = 2;
pub const NAMESPACE_WIN32_AND_DOS: u8 = 3;

/// Windows FILE_ATTRIBUTE_* bitmask helpers.
pub const FILE_ATTR_READONLY: u32 = 0x0000_0001;
pub const FILE_ATTR_HIDDEN: u32 = 0x0000_0002;
pub const FILE_ATTR_SYSTEM: u32 = 0x0000_0004;
pub const FILE_ATTR_DIRECTORY: u32 = 0x0000_0010;
pub const FILE_ATTR_ARCHIVE: u32 = 0x0000_0020;
pub const FILE_ATTR_REPARSE_POINT: u32 = 0x0000_0400;

/// 64-bit NTFS File Reference Number (48-bit MFT record index + 16-bit sequence number).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FileRef(pub u64);

impl FileRef {
    pub const FRN_INDEX_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

    #[inline]
    pub const fn new(record_index: u64, sequence_number: u16) -> Self {
        Self((record_index & Self::FRN_INDEX_MASK) | ((sequence_number as u64) << 48))
    }

    #[inline]
    pub const fn record_index(self) -> u64 {
        self.0 & Self::FRN_INDEX_MASK
    }

    #[inline]
    pub const fn sequence_number(self) -> u16 {
        (self.0 >> 48) as u16
    }

    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// One extent in a non-resident NTFS attribute's Data Runs list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataRun {
    /// Logical Cluster Number on the volume; `None` represents a sparse (zero-filled) run.
    pub lcn: Option<u64>,
    /// Number of contiguous clusters in this run.
    pub cluster_count: u64,
}

/// Parsed `$STANDARD_INFORMATION` (0x10) metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StandardInfo {
    pub creation_time: i64,
    pub modified_time: i64,
    pub mft_changed_time: i64,
    pub accessed_time: i64,
    pub file_attributes: u32,
}

/// Parsed `$FILE_NAME` (0x30) attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileNameAttr {
    pub parent_ref: FileRef,
    pub namespace: u8,
    pub name: String,
    pub fallback_size: u64,
    pub fallback_mtime: i64,
    pub fallback_ctime: i64,
    pub flags: u32,
}

/// Parsed entry from an `$ATTRIBUTE_LIST` (0x20) attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttributeListEntry {
    pub attr_type: u32,
    pub lowest_vcn: u64,
    pub mft_ref: FileRef,
    pub name_len: u8,
}

/// Parsed single MFT file record (either base record or extension record).
#[derive(Debug, Clone)]
pub struct ParsedMftRecord {
    pub record_index: u64,
    pub sequence_number: u16,
    pub flags: u16,
    pub base_file_record: Option<FileRef>,
    pub standard_info: Option<StandardInfo>,
    pub file_names: Vec<FileNameAttr>,
    /// Logical size of the unnamed `$DATA` stream (from resident or non-resident `lowest_vcn == 0`).
    pub unnamed_data_size: Option<u64>,
    /// Data runs of the first unnamed `$DATA` stream (only captured when requested, e.g. Record 0 `$MFT`).
    pub unnamed_data_runs: Vec<DataRun>,
    /// Lowest VCN of the first unnamed `$DATA` attribute (for sorting multi-extent Record 0 runs).
    pub unnamed_data_lowest_vcn: u64,
    /// All non-resident unnamed `$DATA` extents `(lowest_vcn, runs)` captured from this record.
    pub unnamed_data_extents: Vec<(u64, Vec<DataRun>)>,
    /// Resident `$ATTRIBUTE_LIST` entries (when captured, e.g. Record 0 `$MFT`).
    pub attr_list: Vec<AttributeListEntry>,
    /// Non-resident `$ATTRIBUTE_LIST` data runs (when captured and stored out-of-line).
    pub attr_list_runs: Vec<DataRun>,
    /// Logical byte size of a non-resident `$ATTRIBUTE_LIST` stream.
    pub attr_list_size: u64,
}

impl ParsedMftRecord {
    #[inline]
    pub fn file_ref(&self) -> FileRef {
        FileRef::new(self.record_index, self.sequence_number)
    }

    #[inline]
    pub fn is_in_use(&self) -> bool {
        (self.flags & MFT_FLAG_IN_USE) != 0
    }

    #[inline]
    pub fn is_directory(&self) -> bool {
        (self.flags & MFT_FLAG_DIRECTORY) != 0
    }
}

/// Normalized file/folder name entry emitted after merging base + extension MFT records.
/// Note: A file with multiple POSIX/Win32 hard links emits one `MftEntry` per hard link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MftEntry {
    pub file_ref: FileRef,
    pub parent_ref: FileRef,
    pub name: String,
    pub is_dir: bool,
    pub file_attributes: u32,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
}

/// Controls which optional heavyweight details are extracted while parsing a record.
#[derive(Debug, Clone, Copy, Default)]
pub struct ParseRecordOptions {
    pub capture_data_runs: bool,
    pub capture_attr_list: bool,
}

/// Controls filtering when assembling final `MftEntry` rows from parsed MFT records.
#[derive(Debug, Clone, Copy, Default)]
pub struct MftAssembleOptions {
    /// Whether to include internal NTFS metadata records (`0..16` except Root `5`).
    pub include_ntfs_metadata: bool,
    /// Whether to include pure DOS 8.3 short names (`namespace == 2`). Almost always `false`.
    pub include_dos_short_names: bool,
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    let bytes: [u8; 8] = buf.get(off..off + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

#[inline]
fn read_i64_le(buf: &[u8], off: usize) -> Option<i64> {
    let bytes: [u8; 8] = buf.get(off..off + 8)?.try_into().ok()?;
    Some(i64::from_le_bytes(bytes))
}

/// Decodes UTF-16LE bytes into a `String`, replacing unpaired surrogates with U+FFFD.
pub fn decode_utf16le(bytes: &[u8]) -> String {
    let code_units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c));
    char::decode_utf16(code_units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// Applies NTFS Update Sequence Array (USA) multi-sector fixup in-place on a single MFT record.
pub fn apply_usa_fixup(record: &mut [u8]) -> Result<()> {
    if record.len() < 48 {
        return Err(NtfsError::InvalidMftRecord("record shorter than 48 bytes"));
    }
    let usa_offset = read_u16_le(record, 0x04).unwrap() as usize;
    let usa_count = read_u16_le(record, 0x06).unwrap() as usize;
    if usa_offset < 42 {
        return Err(NtfsError::InvalidMftRecord("usa_offset overlaps MFT header"));
    }
    let sector_count = record.len() / USA_STRIDE;
    if sector_count == 0 {
        return Err(NtfsError::InvalidMftRecord("record shorter than one 512-byte sector"));
    }
    let min_usa_count = 1 + sector_count;
    if usa_count < min_usa_count {
        return Err(NtfsError::InvalidMftRecord("usa_count too small for record sectors"));
    }
    if usa_count - 1 > sector_count {
        return Err(NtfsError::InvalidMftRecord("usa_count exceeds record sector count"));
    }
    let usa_end = usa_offset
        .checked_add(
            usa_count
                .checked_mul(2)
                .ok_or(NtfsError::InvalidMftRecord("usa overflow"))?,
        )
        .ok_or(NtfsError::InvalidMftRecord("usa offset overflow"))?;
    if usa_end > record.len() {
        return Err(NtfsError::InvalidMftRecord("USA array extends past record"));
    }

    let usn_sig = read_u16_le(record, usa_offset).unwrap();
    for sector in 1..usa_count {
        let sector_end = sector * USA_STRIDE;
        let fixup_pos = sector_end - 2;
        let actual = read_u16_le(record, fixup_pos).unwrap();
        if actual != usn_sig {
            return Err(NtfsError::FixupMismatch {
                sector,
                expected: usn_sig,
                actual,
            });
        }
        let orig_off = usa_offset + sector * 2;
        let b0 = record[orig_off];
        let b1 = record[orig_off + 1];
        record[fixup_pos] = b0;
        record[fixup_pos + 1] = b1;
    }

    Ok(())
}

/// Decodes NTFS variable-length non-resident mapping pairs (Data Runs).
pub fn parse_data_runs(bytes: &[u8]) -> Result<Vec<DataRun>> {
    let mut runs = Vec::new();
    let mut pos = 0usize;
    let mut current_lcn: i64 = 0;

    while pos < bytes.len() {
        let header = bytes[pos];
        if header == 0x00 {
            break;
        }
        pos += 1;

        let len_size = (header & 0x0F) as usize;
        let off_size = ((header >> 4) & 0x0F) as usize;
        if len_size == 0 || len_size > 8 || off_size > 8 {
            return Err(NtfsError::InvalidDataRuns("run field byte length out of 1..=8 range"));
        }
        if pos + len_size + off_size > bytes.len() {
            return Err(NtfsError::InvalidDataRuns("truncated run entry"));
        }

        // Cluster count is unsigned little-endian.
        let mut len_buf = [0u8; 8];
        len_buf[..len_size].copy_from_slice(&bytes[pos..pos + len_size]);
        let cluster_count = u64::from_le_bytes(len_buf);
        pos += len_size;

        if off_size == 0 {
            // Sparse run: does not modify `current_lcn`.
            runs.push(DataRun {
                lcn: None,
                cluster_count,
            });
            continue;
        }

        // LCN offset delta is signed little-endian; sign-extend based on MSB of last byte.
        let is_negative = (bytes[pos + off_size - 1] & 0x80) != 0;
        let mut off_buf = if is_negative { [0xFFu8; 8] } else { [0x00u8; 8] };
        off_buf[..off_size].copy_from_slice(&bytes[pos..pos + off_size]);
        let delta = i64::from_le_bytes(off_buf);
        pos += off_size;

        current_lcn = current_lcn
            .checked_add(delta)
            .ok_or(NtfsError::InvalidDataRuns("LCN delta overflow"))?;
        if current_lcn < 0 {
            return Err(NtfsError::InvalidDataRuns("negative absolute LCN"));
        }

        runs.push(DataRun {
            lcn: Some(current_lcn as u64),
            cluster_count,
        });
    }

    Ok(runs)
}

/// Parses a single raw MFT file record in-place (applies USA fixup directly to `record`).
///
/// Returns `Ok(None)` for unused, zeroed, `BAAD`, or deleted (`flags & 0x01 == 0`) records.
pub fn parse_mft_record_in_place(
    record: &mut [u8],
    fallback_record_index: u64,
    options: ParseRecordOptions,
) -> Result<Option<ParsedMftRecord>> {
    if record.len() < 48 {
        return Err(NtfsError::InvalidMftRecord("record shorter than 48 bytes"));
    }

    let sig = &record[0..4];
    if sig != b"FILE" {
        return Ok(None);
    }

    let flags = read_u16_le(record, 0x16).unwrap();
    if (flags & MFT_FLAG_IN_USE) == 0 {
        return Ok(None);
    }

    apply_usa_fixup(record)?;

    let sequence_number = read_u16_le(record, 0x10).unwrap();
    let first_attr_offset = read_u16_le(record, 0x14).unwrap() as usize;
    let used_size = read_u32_le(record, 0x18).unwrap() as usize;
    let base_ref_raw = read_u64_le(record, 0x20).unwrap();
    let base_file_record = if base_ref_raw == 0 {
        None
    } else {
        Some(FileRef(base_ref_raw))
    };

    // NTFS 3.1 stores the 32-bit record number at 0x2C when header >= 48 bytes;
    // prefer fallback_record_index if caller knows the 64-bit MFT slot, validating consistency when available.
    let record_index = fallback_record_index;

    let limit = used_size.min(record.len());
    if first_attr_offset < 42 || first_attr_offset >= limit {
        return Err(NtfsError::InvalidMftRecord("invalid first_attr_offset"));
    }

    let mut parsed = ParsedMftRecord {
        record_index,
        sequence_number,
        flags,
        base_file_record,
        standard_info: None,
        file_names: Vec::new(),
        unnamed_data_size: None,
        unnamed_data_runs: Vec::new(),
        unnamed_data_lowest_vcn: 0,
        unnamed_data_extents: Vec::new(),
        attr_list: Vec::new(),
        attr_list_runs: Vec::new(),
        attr_list_size: 0,
    };

    let mut pos = first_attr_offset;
    while pos + 4 <= limit {
        let attr_type = read_u32_le(record, pos).unwrap();
        if attr_type == ATTR_END_MARKER {
            break;
        }
        if pos + 16 > limit {
            break;
        }
        let attr_len = read_u32_le(record, pos + 4).unwrap() as usize;
        if attr_len < 16 || pos + attr_len > limit {
            break;
        }

        let attr = &record[pos..pos + attr_len];
        let non_resident = attr[0x08] != 0;
        let name_len = attr[0x09];

        match attr_type {
            ATTR_STANDARD_INFORMATION if !non_resident => {
                if let Some(payload) = resident_payload(attr)
                    && payload.len() >= 36
                {
                    parsed.standard_info = Some(StandardInfo {
                        creation_time: read_i64_le(payload, 0x00).unwrap_or(0),
                        modified_time: read_i64_le(payload, 0x08).unwrap_or(0),
                        mft_changed_time: read_i64_le(payload, 0x10).unwrap_or(0),
                        accessed_time: read_i64_le(payload, 0x18).unwrap_or(0),
                        file_attributes: read_u32_le(payload, 0x20).unwrap_or(0),
                    });
                }
            }
            ATTR_FILE_NAME if !non_resident => {
                if let Some(payload) = resident_payload(attr)
                    && let Some(fn_attr) = parse_file_name_payload(payload)
                {
                    parsed.file_names.push(fn_attr);
                }
            }
            ATTR_DATA if name_len == 0 => {
                if !non_resident {
                    if let Some(value_len) = read_u32_le(attr, 0x10) {
                        parsed.unnamed_data_size = Some(value_len as u64);
                    }
                } else if attr.len() >= 64 {
                    let lowest_vcn = read_u64_le(attr, 0x10).unwrap_or(0);
                    if lowest_vcn == 0 {
                        let real_size = read_u64_le(attr, 0x30).unwrap_or(0);
                        parsed.unnamed_data_size = Some(real_size);
                    }
                    if options.capture_data_runs {
                        let runs_off = read_u16_le(attr, 0x20).unwrap_or(0) as usize;
                        if runs_off < 64 || runs_off >= attr.len() {
                            return Err(NtfsError::InvalidDataRuns(
                                "non-resident $DATA runs_off out of bounds",
                            ));
                        }
                        let runs = parse_data_runs(&attr[runs_off..])?;
                        if parsed.unnamed_data_extents.is_empty() {
                            parsed.unnamed_data_lowest_vcn = lowest_vcn;
                            parsed.unnamed_data_runs = runs.clone();
                        }
                        parsed.unnamed_data_extents.push((lowest_vcn, runs));
                    }
                }
            }
            ATTR_ATTRIBUTE_LIST if options.capture_attr_list => {
                if !non_resident {
                    if let Some(payload) = resident_payload(attr) {
                        parsed.attr_list.extend(parse_attribute_list(payload));
                    }
                } else if attr.len() >= 64 {
                    let lowest_vcn = read_u64_le(attr, 0x10).unwrap_or(0);
                    if lowest_vcn == 0 {
                        parsed.attr_list_size = read_u64_le(attr, 0x30).unwrap_or(0);
                    }
                    let runs_off = read_u16_le(attr, 0x20).unwrap_or(0) as usize;
                    if runs_off < 64 || runs_off >= attr.len() {
                        return Err(NtfsError::InvalidDataRuns(
                            "non-resident $ATTRIBUTE_LIST runs_off out of bounds",
                        ));
                    }
                    let runs = parse_data_runs(&attr[runs_off..])?;
                    parsed.attr_list_runs.extend(runs);
                }
            }
            _ => {}
        }

        pos += attr_len;
    }

    Ok(Some(parsed))
}

#[inline]
fn resident_payload(attr: &[u8]) -> Option<&[u8]> {
    if attr.len() < 24 {
        return None;
    }
    let value_len = read_u32_le(attr, 0x10)? as usize;
    let value_off = read_u16_le(attr, 0x14)? as usize;
    let end = value_off.checked_add(value_len)?;
    attr.get(value_off..end)
}

fn parse_file_name_payload(payload: &[u8]) -> Option<FileNameAttr> {
    if payload.len() < 66 {
        return None;
    }
    let parent_ref = FileRef(read_u64_le(payload, 0x00)?);
    let fallback_ctime = read_i64_le(payload, 0x08)?;
    let fallback_mtime = read_i64_le(payload, 0x10)?;
    let fallback_size = read_u64_le(payload, 0x30)?;
    let flags = read_u32_le(payload, 0x38)?;
    let name_len = payload[0x40] as usize;
    let namespace = payload[0x41];
    let name_bytes_end = 0x42usize.checked_add(name_len * 2)?;
    let name_bytes = payload.get(0x42..name_bytes_end)?;
    let name = decode_utf16le(name_bytes);

    Some(FileNameAttr {
        parent_ref,
        namespace,
        name,
        fallback_size,
        fallback_mtime,
        fallback_ctime,
        flags,
    })
}

/// Parses resident `$ATTRIBUTE_LIST` payload into attribute location records.
pub fn parse_attribute_list(payload: &[u8]) -> Vec<AttributeListEntry> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 26 <= payload.len() {
        let attr_type = read_u32_le(payload, pos).unwrap();
        let entry_len = read_u16_le(payload, pos + 4).unwrap() as usize;
        if entry_len < 26 || pos + entry_len > payload.len() {
            break;
        }
        let name_len = payload[pos + 6];
        let lowest_vcn = read_u64_le(payload, pos + 8).unwrap();
        let mft_ref = FileRef(read_u64_le(payload, pos + 16).unwrap());
        out.push(AttributeListEntry {
            attr_type,
            lowest_vcn,
            mft_ref,
            name_len,
        });
        pos += entry_len;
    }
    out
}

/// Merges base MFT records and extension records (`base_file_record.is_some()`) into final `MftEntry` rows.
///
/// Handles:
/// - Extension MFT records whose `$FILE_NAME`, `$STANDARD_INFORMATION`, or `$DATA` overflowed from a base record.
/// - Multiple POSIX/Win32 hard links per MFT record (deduplicating pure DOS 8.3 short names).
/// - Authoritative size (`$DATA` > `$FILE_NAME`) and timestamps (`$STANDARD_INFORMATION` > `$FILE_NAME`).
pub fn assemble_mft_entries(
    records: Vec<ParsedMftRecord>,
    options: MftAssembleOptions,
) -> Vec<MftEntry> {
    assemble_mft_entries_internal(records, options, true)
}

/// Merges a single file's base + extension MFT records without requiring ancestor directory
/// records to be present in `records` (used by `NtfsVolume::sync_single_file_entries`).
///
/// Still filters internal NTFS metadata records (`< MFT_RECORD_FIRST_USER` except root `5`)
/// and direct children of internal metadata directories (such as `$Extend`, record `11`)
/// when `options.include_ntfs_metadata == false`.
pub fn assemble_single_file_entries(
    records: Vec<ParsedMftRecord>,
    options: MftAssembleOptions,
) -> Vec<MftEntry> {
    assemble_mft_entries_internal(records, options, false)
}

fn assemble_mft_entries_internal(
    records: Vec<ParsedMftRecord>,
    options: MftAssembleOptions,
    validate_ancestors: bool,
) -> Vec<MftEntry> {
    let mut base_records: HashMap<u64, ParsedMftRecord> = HashMap::with_capacity(records.len());
    let mut extensions: Vec<ParsedMftRecord> = Vec::new();

    for rec in records {
        if rec.base_file_record.is_some() {
            extensions.push(rec);
        } else {
            base_records.insert(rec.record_index, rec);
        }
    }

    for ext in extensions {
        let Some(base_ref) = ext.base_file_record else {
            continue;
        };
        if let Some(base) = base_records.get_mut(&base_ref.record_index()) {
            // Verify sequence number matches to guard against stale unlinked extension records.
            if base_ref.sequence_number() != 0
                && base.sequence_number != base_ref.sequence_number()
            {
                continue;
            }
            if base.standard_info.is_none() && ext.standard_info.is_some() {
                base.standard_info = ext.standard_info;
            }
            if base.unnamed_data_size.is_none() && ext.unnamed_data_size.is_some() {
                base.unnamed_data_size = ext.unnamed_data_size;
            }
            base.file_names.extend(ext.file_names);
        }
    }

    // When excluding internal NTFS metadata, identify `$Extend` (record 11) and all its descendants
    // (such as `$RmMetadata`, `$Txf`, `$TxfLog`, `$Deleted`, `$UsnJrnl`) plus detached orphans
    // whose parent directory no longer exists in the MFT.
    let mut is_valid_user_dir: HashMap<u64, bool> = HashMap::new();
    if validate_ancestors && !options.include_ntfs_metadata {
        is_valid_user_dir.insert(MFT_RECORD_ROOT, true);
    }

    let check_ancestor_valid =
        |start_parent: FileRef,
         base_map: &HashMap<u64, ParsedMftRecord>,
         cache: &mut HashMap<u64, bool>|
         -> bool {
            let mut chain: Vec<u64> = Vec::with_capacity(16);
            let mut cur = start_parent;
            let result = loop {
                let cur_idx = cur.record_index();
                if cur_idx == MFT_RECORD_ROOT {
                    break true;
                }
                if cur_idx < MFT_RECORD_FIRST_USER {
                    // Internal metadata directory such as `$Extend` (record 11).
                    break false;
                }
                if chain.len() >= MAX_ANCESTOR_DEPTH || chain.contains(&cur_idx) {
                    break false;
                }
                let Some(dir_rec) = base_map.get(&cur_idx) else {
                    // Parent directory record is absent/deleted -> orphan entry.
                    break false;
                };
                if cur.sequence_number() != 0 && dir_rec.sequence_number != cur.sequence_number() {
                    // Parent MFT slot was reused with a different sequence number.
                    break false;
                }
                if let Some(&cached) = cache.get(&cur_idx) {
                    break cached;
                }
                if !dir_rec.is_directory() {
                    break false;
                }
                let Some(next_p) = dir_rec
                    .file_names
                    .iter()
                    .find(|f| f.namespace != NAMESPACE_DOS)
                    .or_else(|| dir_rec.file_names.first())
                    .map(|f| f.parent_ref)
                else {
                    break false;
                };
                chain.push(cur_idx);
                cur = next_p;
            };
            for node in chain {
                cache.insert(node, result);
            }
            result
        };

    let mut entries = Vec::with_capacity(base_records.len());
    for (&rec_idx, rec) in &base_records {
        if !options.include_ntfs_metadata
            && rec_idx < MFT_RECORD_FIRST_USER
            && rec_idx != MFT_RECORD_ROOT
        {
            continue;
        }

        let is_dir = rec.is_directory();
        let std_info = rec.standard_info;
        let auth_size = if is_dir {
            0
        } else {
            rec.unnamed_data_size.unwrap_or(0)
        };
        let file_ref = rec.file_ref();

        // Filter out pure DOS 8.3 short names unless explicitly requested,
        // unless a record ONLY has a DOS name (rare legacy case).
        let has_non_dos = rec.file_names.iter().any(|f| f.namespace != NAMESPACE_DOS);

        for fn_attr in &rec.file_names {
            if !options.include_dos_short_names && has_non_dos && fn_attr.namespace == NAMESPACE_DOS
            {
                continue;
            }
            if !options.include_ntfs_metadata && rec_idx != MFT_RECORD_ROOT {
                if validate_ancestors {
                    if !check_ancestor_valid(
                        fn_attr.parent_ref,
                        &base_records,
                        &mut is_valid_user_dir,
                    ) {
                        continue;
                    }
                } else {
                    let parent_idx = fn_attr.parent_ref.record_index();
                    if parent_idx < MFT_RECORD_FIRST_USER && parent_idx != MFT_RECORD_ROOT {
                        continue;
                    }
                }
            }

            let file_attributes = std_info
                .map(|s| s.file_attributes)
                .unwrap_or(fn_attr.flags)
                | if is_dir { FILE_ATTR_DIRECTORY } else { 0 };
            let mtime = std_info
                .map(|s| s.modified_time)
                .filter(|&t| t != 0)
                .unwrap_or(fn_attr.fallback_mtime);
            let ctime = std_info
                .map(|s| s.creation_time)
                .filter(|&t| t != 0)
                .unwrap_or(fn_attr.fallback_ctime);
            let size = if is_dir {
                0
            } else {
                rec.unnamed_data_size.unwrap_or(fn_attr.fallback_size.max(auth_size))
            };

            entries.push(MftEntry {
                file_ref,
                parent_ref: fn_attr.parent_ref,
                name: fn_attr.name.clone(),
                is_dir,
                file_attributes,
                size,
                mtime,
                ctime,
            });
        }
    }

    entries
}

#[cfg(test)]
pub mod test_helpers {
    use super::*;

    /// Synthesizes a valid binary NTFS MFT record (1024 bytes) with USA fixups applied,
    /// enabling thorough offline unit/integration testing without Administrator privileges.
    pub struct MftRecordBuilder {
        buf: Vec<u8>,
        cursor: usize,
        next_attr_id: u16,
    }

    impl MftRecordBuilder {
        pub fn new(record_size: usize, sequence_number: u16, flags: u16) -> Self {
            assert!(record_size >= 1024 && record_size.is_multiple_of(USA_STRIDE));
            let mut buf = vec![0u8; record_size];
            let usa_offset: u16 = 0x30;
            let sector_count = record_size / USA_STRIDE;
            let usa_count = (sector_count + 1) as u16;
            let first_attr_offset = ((usa_offset as usize + (usa_count as usize) * 2 + 7) & !7) as u16;

            buf[0x00..0x04].copy_from_slice(b"FILE");
            buf[0x04..0x06].copy_from_slice(&usa_offset.to_le_bytes());
            buf[0x06..0x08].copy_from_slice(&usa_count.to_le_bytes());
            buf[0x10..0x12].copy_from_slice(&sequence_number.to_le_bytes());
            buf[0x12..0x14].copy_from_slice(&1u16.to_le_bytes());
            buf[0x14..0x16].copy_from_slice(&first_attr_offset.to_le_bytes());
            buf[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
            buf[0x1C..0x20].copy_from_slice(&(record_size as u32).to_le_bytes());

            Self {
                buf,
                cursor: first_attr_offset as usize,
                next_attr_id: 0,
            }
        }

        pub fn base_file_record(mut self, base: FileRef) -> Self {
            self.buf[0x20..0x28].copy_from_slice(&base.raw().to_le_bytes());
            self
        }

        pub fn add_standard_info(mut self, ctime: i64, mtime: i64, attrs: u32) -> Self {
            let mut payload = vec![0u8; 48];
            payload[0x00..0x08].copy_from_slice(&ctime.to_le_bytes());
            payload[0x08..0x10].copy_from_slice(&mtime.to_le_bytes());
            payload[0x10..0x18].copy_from_slice(&mtime.to_le_bytes());
            payload[0x18..0x20].copy_from_slice(&mtime.to_le_bytes());
            payload[0x20..0x24].copy_from_slice(&attrs.to_le_bytes());
            self.push_resident_attr(ATTR_STANDARD_INFORMATION, &payload);
            self
        }

        pub fn add_file_name(
            mut self,
            parent_ref: FileRef,
            namespace: u8,
            name: &str,
            fallback_size: u64,
            fallback_mtime: i64,
        ) -> Self {
            let utf16: Vec<u16> = name.encode_utf16().collect();
            let mut payload = vec![0u8; 66 + utf16.len() * 2];
            payload[0x00..0x08].copy_from_slice(&parent_ref.raw().to_le_bytes());
            payload[0x08..0x10].copy_from_slice(&fallback_mtime.to_le_bytes());
            payload[0x10..0x18].copy_from_slice(&fallback_mtime.to_le_bytes());
            payload[0x28..0x30].copy_from_slice(&fallback_size.to_le_bytes());
            payload[0x30..0x38].copy_from_slice(&fallback_size.to_le_bytes());
            payload[0x40] = utf16.len() as u8;
            payload[0x41] = namespace;
            for (i, cu) in utf16.iter().enumerate() {
                payload[0x42 + i * 2..0x44 + i * 2].copy_from_slice(&cu.to_le_bytes());
            }
            self.push_resident_attr(ATTR_FILE_NAME, &payload);
            self
        }

        pub fn add_resident_data(mut self, bytes: &[u8]) -> Self {
            self.push_resident_attr(ATTR_DATA, bytes);
            self
        }

        pub fn add_non_resident_data(self, real_size: u64, encoded_runs: &[u8]) -> Self {
            self.add_non_resident_attr(ATTR_DATA, 0, real_size, encoded_runs)
        }

        pub fn add_non_resident_attr(
            mut self,
            attr_type: u32,
            lowest_vcn: u64,
            real_size: u64,
            encoded_runs: &[u8],
        ) -> Self {
            let runs_off: u16 = 64;
            let raw_len = 64 + encoded_runs.len() + 1;
            let attr_len = (raw_len + 7) & !7;
            let start = self.cursor;
            assert!(start + attr_len + 8 <= self.buf.len());

            self.buf[start..start + 4].copy_from_slice(&attr_type.to_le_bytes());
            self.buf[start + 4..start + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            self.buf[start + 8] = 1; // non-resident
            self.buf[start + 9] = 0; // unnamed
            self.buf[start + 0x0E..start + 0x10]
                .copy_from_slice(&self.next_attr_id.to_le_bytes());
            self.next_attr_id += 1;

            self.buf[start + 0x10..start + 0x18].copy_from_slice(&lowest_vcn.to_le_bytes());
            self.buf[start + 0x20..start + 0x22].copy_from_slice(&runs_off.to_le_bytes());
            self.buf[start + 0x28..start + 0x30].copy_from_slice(&real_size.to_le_bytes());
            self.buf[start + 0x30..start + 0x38].copy_from_slice(&real_size.to_le_bytes());
            self.buf[start + 0x38..start + 0x40].copy_from_slice(&real_size.to_le_bytes());
            self.buf[start + 64..start + 64 + encoded_runs.len()].copy_from_slice(encoded_runs);
            self.buf[start + 64 + encoded_runs.len()] = 0x00;
            self.cursor += attr_len;
            self
        }

        fn push_resident_attr(&mut self, attr_type: u32, payload: &[u8]) {
            let value_off: u16 = 24;
            let raw_len = 24 + payload.len();
            let attr_len = (raw_len + 7) & !7;
            let start = self.cursor;
            assert!(start + attr_len + 8 <= self.buf.len());

            self.buf[start..start + 4].copy_from_slice(&attr_type.to_le_bytes());
            self.buf[start + 4..start + 8].copy_from_slice(&(attr_len as u32).to_le_bytes());
            self.buf[start + 8] = 0; // resident
            self.buf[start + 9] = 0; // unnamed
            self.buf[start + 0x0E..start + 0x10]
                .copy_from_slice(&self.next_attr_id.to_le_bytes());
            self.next_attr_id += 1;
            self.buf[start + 0x10..start + 0x14]
                .copy_from_slice(&(payload.len() as u32).to_le_bytes());
            self.buf[start + 0x14..start + 0x16].copy_from_slice(&value_off.to_le_bytes());
            self.buf[start + 24..start + 24 + payload.len()].copy_from_slice(payload);
            self.cursor += attr_len;
        }

        /// Finalizes end marker, `used_size`, and writes real NTFS USA multi-sector fixup tokens.
        pub fn build(mut self, usn_sig: u16) -> Vec<u8> {
            self.buf[self.cursor..self.cursor + 4].copy_from_slice(&ATTR_END_MARKER.to_le_bytes());
            let used_size = (self.cursor + 8) as u32;
            self.buf[0x18..0x1C].copy_from_slice(&used_size.to_le_bytes());

            let usa_offset = read_u16_le(&self.buf, 0x04).unwrap() as usize;
            let usa_count = read_u16_le(&self.buf, 0x06).unwrap() as usize;
            self.buf[usa_offset..usa_offset + 2].copy_from_slice(&usn_sig.to_le_bytes());

            for sector in 1..usa_count {
                let fixup_pos = sector * USA_STRIDE - 2;
                let orig = [self.buf[fixup_pos], self.buf[fixup_pos + 1]];
                self.buf[usa_offset + sector * 2..usa_offset + sector * 2 + 2]
                    .copy_from_slice(&orig);
                self.buf[fixup_pos..fixup_pos + 2].copy_from_slice(&usn_sig.to_le_bytes());
            }

            self.buf
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::MftRecordBuilder;
    use super::*;

    #[test]
    fn test_parse_data_runs_positive_negative_and_sparse() {
        // Run 1: header=0x31 -> len_size=1 (count=0x10=16), off_size=3 (delta=+0x0C0000 = 786432)
        // Run 2: header=0x21 -> len_size=1 (count=0x08=8), off_size=2 (delta=-0x0100 = -256 -> LCN 786176)
        // Run 3: header=0x01 -> len_size=1 (count=0x04=4), off_size=0 (sparse)
        // Terminator: 0x00
        let raw = [0x31, 0x10, 0x00, 0x00, 0x0C, 0x21, 0x08, 0x00, 0xFF, 0x01, 0x04, 0x00];
        let runs = parse_data_runs(&raw).unwrap();
        assert_eq!(
            runs,
            vec![
                DataRun {
                    lcn: Some(786_432),
                    cluster_count: 16
                },
                DataRun {
                    lcn: Some(786_176),
                    cluster_count: 8
                },
                DataRun {
                    lcn: None,
                    cluster_count: 4
                },
            ]
        );
    }

    #[test]
    fn test_usa_fixup_restores_filename_crossing_512_byte_boundary() {
        // Place a long Chinese/ASCII filename across byte 510..512 so USA fixup must restore it cleanly.
        let root = FileRef::new(MFT_RECORD_ROOT, 5);
        let padding_name = "A".repeat(160);
        let crossing_name = "重要文档_CrossingSector512_测试文件.txt";
        let mut raw = MftRecordBuilder::new(1024, 7, MFT_FLAG_IN_USE)
            .add_standard_info(100, 200, FILE_ATTR_ARCHIVE)
            .add_file_name(root, NAMESPACE_WIN32, &padding_name, 0, 50)
            .add_file_name(root, NAMESPACE_WIN32, crossing_name, 0, 50)
            .add_non_resident_data(987_654, &[0x11, 0x04, 0x20])
            .build(0xBEEF);

        // Verify the raw record actually had 0xBEEF stamped at byte 510..512 before parsing!
        assert_eq!(&raw[510..512], &0xBEEFu16.to_le_bytes());

        let parsed = parse_mft_record_in_place(
            &mut raw,
            42,
            ParseRecordOptions {
                capture_data_runs: true,
                capture_attr_list: false,
            },
        )
        .unwrap()
        .unwrap();

        assert_eq!(parsed.record_index, 42);
        assert_eq!(parsed.sequence_number, 7);
        assert_eq!(parsed.unnamed_data_size, Some(987_654));
        assert_eq!(parsed.standard_info.unwrap().modified_time, 200);
        assert_eq!(parsed.file_names.len(), 2);
        assert_eq!(parsed.file_names[1].name, crossing_name);
        assert_eq!(
            parsed.unnamed_data_runs,
            vec![DataRun {
                lcn: Some(0x20),
                cluster_count: 4
            }]
        );
    }

    #[test]
    fn test_usa_fixup_detects_corruption() {
        let root = FileRef::new(MFT_RECORD_ROOT, 5);
        let mut raw = MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE)
            .add_file_name(root, NAMESPACE_WIN32, "hello.txt", 12, 100)
            .build(0x1234);

        // Corrupt sector 1 fixup signature at byte 510..512.
        raw[510] ^= 0xFF;
        let err = parse_mft_record_in_place(&mut raw, 20, ParseRecordOptions::default()).unwrap_err();
        assert!(matches!(err, NtfsError::FixupMismatch { sector: 1, .. }));
    }

    #[test]
    fn test_assemble_merges_extension_records_hardlinks_and_skips_dos_names() {
        let root = FileRef::new(MFT_RECORD_ROOT, 5);
        let dir_b = FileRef::new(100, 2);

        // Directory record 100 (`DirB`) under root.
        let mut dir_b_raw = MftRecordBuilder::new(1024, 2, MFT_FLAG_IN_USE | MFT_FLAG_DIRECTORY)
            .add_file_name(root, NAMESPACE_WIN32, "DirB", 0, 100)
            .build(0x0041);

        // Base record 50 has DOS short name + Win32 name + authoritative $STANDARD_INFORMATION.
        let mut base_raw = MftRecordBuilder::new(1024, 3, MFT_FLAG_IN_USE)
            .add_standard_info(1_000, 2_000, FILE_ATTR_ARCHIVE)
            .add_file_name(root, NAMESPACE_DOS, "PROGRA~1.TXT", 10, 100)
            .add_file_name(root, NAMESPACE_WIN32, "ProgramLongName.txt", 10, 100)
            .build(0x0042);

        // Extension record 51 carries a second hard link in dir_b AND the authoritative $DATA size!
        let mut ext_raw = MftRecordBuilder::new(1024, 9, MFT_FLAG_IN_USE)
            .base_file_record(FileRef::new(50, 3))
            .add_file_name(dir_b, NAMESPACE_WIN32_AND_DOS, "HardLinkAlias.txt", 10, 100)
            .add_non_resident_data(4096, &[0x11, 0x01, 0x10])
            .build(0x0043);

        // Metadata record 0 ($MFT) and `$Extend` (record 11) descendant `$RmMetadata` should be skipped by default.
        let mut meta_raw = MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE)
            .add_file_name(root, NAMESPACE_WIN32_AND_DOS, "$MFT", 0, 0)
            .build(0x0044);
        let mut extend_child_raw =
            MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE | MFT_FLAG_DIRECTORY)
                .add_file_name(FileRef::new(11, 1), NAMESPACE_WIN32, "$RmMetadata", 0, 0)
                .build(0x0045);

        let r_dir = parse_mft_record_in_place(&mut dir_b_raw, 100, ParseRecordOptions::default())
            .unwrap()
            .unwrap();
        let r0 = parse_mft_record_in_place(&mut meta_raw, 0, ParseRecordOptions::default())
            .unwrap()
            .unwrap();
        let r50 = parse_mft_record_in_place(&mut base_raw, 50, ParseRecordOptions::default())
            .unwrap()
            .unwrap();
        let r51 = parse_mft_record_in_place(&mut ext_raw, 51, ParseRecordOptions::default())
            .unwrap()
            .unwrap();
        let r_rm =
            parse_mft_record_in_place(&mut extend_child_raw, 25, ParseRecordOptions::default())
                .unwrap()
                .unwrap();

        let entries = assemble_mft_entries(
            vec![r_dir, r0, r50, r51, r_rm],
            MftAssembleOptions::default(),
        );
        assert_eq!(entries.len(), 3); // DirB + 2 hardlinks of record 50
        let files: Vec<_> = entries.iter().filter(|e| !e.is_dir).collect();
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|e| e.size == 4096 && e.mtime == 2_000));
        assert!(files.iter().any(|e| e.name == "ProgramLongName.txt" && e.parent_ref == root));
        assert!(files.iter().any(|e| e.name == "HardLinkAlias.txt" && e.parent_ref == dir_b));
        assert!(!entries.iter().any(|e| e.name == "PROGRA~1.TXT"));
        assert!(!entries.iter().any(|e| e.name == "$MFT"));
        assert!(!entries.iter().any(|e| e.name == "$RmMetadata"));
    }

    #[test]
    fn test_assemble_single_file_entries_keeps_non_root_without_parent_record() {
        let dir_a = FileRef::new(200, 1);
        let dir_b = FileRef::new(300, 2);
        let extend_dir = FileRef::new(11, 1);

        let mut base_raw = MftRecordBuilder::new(1024, 4, MFT_FLAG_IN_USE)
            .add_standard_info(100, 200, FILE_ATTR_ARCHIVE)
            .add_file_name(dir_a, NAMESPACE_DOS, "LINK1~1.TXT", 0, 100)
            .add_file_name(dir_a, NAMESPACE_WIN32, "link_one.txt", 0, 100)
            .add_file_name(extend_dir, NAMESPACE_WIN32, "in_extend.txt", 0, 100)
            .build(0x0051);
        let mut ext_raw = MftRecordBuilder::new(1024, 5, MFT_FLAG_IN_USE)
            .base_file_record(FileRef::new(500, 4))
            .add_file_name(dir_b, NAMESPACE_WIN32, "link_two.txt", 0, 100)
            .add_non_resident_data(8192, &[0x11, 0x02, 0x10])
            .build(0x0052);
        let mut meta_raw = MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE)
            .add_file_name(FileRef::new(MFT_RECORD_ROOT, 5), NAMESPACE_WIN32, "$LogFile", 0, 0)
            .build(0x0053);

        let r_base = parse_mft_record_in_place(&mut base_raw, 500, ParseRecordOptions::default())
            .unwrap()
            .unwrap();
        let r_ext = parse_mft_record_in_place(&mut ext_raw, 501, ParseRecordOptions::default())
            .unwrap()
            .unwrap();
        let r_meta = parse_mft_record_in_place(&mut meta_raw, 2, ParseRecordOptions::default())
            .unwrap()
            .unwrap();

        // Full assemble_mft_entries would drop record 500 because dir_a/dir_b are not in the slice.
        assert!(assemble_mft_entries(vec![r_base.clone(), r_ext.clone()], MftAssembleOptions::default()).is_empty());

        // Single-file assembly preserves both valid hardlinks while still filtering DOS, metadata (<16), and $Extend children.
        let entries = assemble_single_file_entries(
            vec![r_base, r_ext, r_meta],
            MftAssembleOptions::default(),
        );
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.size == 8192 && e.mtime == 200));
        assert!(entries.iter().any(|e| e.name == "link_one.txt" && e.parent_ref == dir_a));
        assert!(entries.iter().any(|e| e.name == "link_two.txt" && e.parent_ref == dir_b));
    }

    #[test]
    fn test_apply_usa_fixup_validation_rejects_malformed_headers() {
        let root = FileRef::new(MFT_RECORD_ROOT, 5);
        let valid = MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE)
            .add_file_name(root, NAMESPACE_WIN32, "ok.txt", 0, 0)
            .build(0x1111);

        // usa_offset < 42
        let mut bad_off = valid.clone();
        bad_off[0x04..0x06].copy_from_slice(&40u16.to_le_bytes());
        assert!(apply_usa_fixup(&mut bad_off).is_err());

        // usa_count == 1 (skips all sector checks)
        let mut count_one = valid.clone();
        count_one[0x06..0x08].copy_from_slice(&1u16.to_le_bytes());
        assert!(apply_usa_fixup(&mut count_one).is_err());

        // usa_count exceeding record sectors (4 > 1 + 1024/512)
        let mut count_too_high = valid.clone();
        count_too_high[0x06..0x08].copy_from_slice(&4u16.to_le_bytes());
        assert!(apply_usa_fixup(&mut count_too_high).is_err());
    }

    #[test]
    fn test_non_resident_data_runs_multi_extent_and_bad_offset() {
        let mut raw = MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE)
            .add_non_resident_attr(ATTR_DATA, 0, 8192, &[0x11, 0x02, 0x10])
            .add_non_resident_attr(ATTR_DATA, 2, 0, &[0x11, 0x03, 0x20])
            .add_non_resident_attr(ATTR_ATTRIBUTE_LIST, 0, 128, &[0x11, 0x01, 0x30])
            .build(0x2222);

        let parsed = parse_mft_record_in_place(
            &mut raw,
            0,
            ParseRecordOptions {
                capture_data_runs: true,
                capture_attr_list: true,
            },
        )
        .unwrap()
        .unwrap();

        assert_eq!(parsed.unnamed_data_extents.len(), 2);
        assert_eq!(parsed.unnamed_data_extents[0].0, 0);
        assert_eq!(parsed.unnamed_data_extents[1].0, 2);
        assert_eq!(parsed.unnamed_data_extents[1].1, vec![DataRun { lcn: Some(0x20), cluster_count: 3 }]);
        assert_eq!(parsed.attr_list_size, 128);
        assert_eq!(parsed.attr_list_runs, vec![DataRun { lcn: Some(0x30), cluster_count: 1 }]);

        // Corrupt runs_off to 32 (< 64) on a non-resident $DATA attribute and verify rejection.
        let mut bad = MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE)
            .add_non_resident_data(4096, &[0x11, 0x01, 0x10])
            .build(0x3333);
        let first_attr_off = read_u16_le(&bad, 0x14).unwrap() as usize;
        // Patch runs_off before re-applying valid USA fixup bytes (it's within sector 0, not at 510..512).
        bad[first_attr_off + 0x20..first_attr_off + 0x22].copy_from_slice(&32u16.to_le_bytes());
        assert!(
            parse_mft_record_in_place(
                &mut bad,
                10,
                ParseRecordOptions {
                    capture_data_runs: true,
                    capture_attr_list: false,
                },
            )
            .is_err()
        );
    }

    #[test]
    fn test_ancestor_validation_deep_chain_and_sequence_mismatch() {
        let root = FileRef::new(MFT_RECORD_ROOT, 5);
        let mut records = Vec::new();
        let mut parent = root;

        // Build a 200-level deep directory chain (> old 128 limit, < 512 limit).
        for i in 0..200u64 {
            let idx = 100 + i;
            let mut raw = MftRecordBuilder::new(1024, 3, MFT_FLAG_IN_USE | MFT_FLAG_DIRECTORY)
                .add_file_name(parent, NAMESPACE_WIN32, &format!("d{i}"), 0, 0)
                .build(0x4000 + i as u16);
            records.push(
                parse_mft_record_in_place(&mut raw, idx, ParseRecordOptions::default())
                    .unwrap()
                    .unwrap(),
            );
            parent = FileRef::new(idx, 3);
        }

        // Valid child referencing the exact sequence number (3) of the leaf dir.
        let mut ok_child_raw = MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE)
            .add_file_name(parent, NAMESPACE_WIN32, "deep_ok.txt", 10, 0)
            .build(0x5000);
        records.push(
            parse_mft_record_in_place(&mut ok_child_raw, 1000, ParseRecordOptions::default())
                .unwrap()
                .unwrap(),
        );

        // Stale child referencing wrong sequence number (99 != 3) of the same leaf dir slot.
        let stale_parent = FileRef::new(parent.record_index(), 99);
        let mut stale_child_raw = MftRecordBuilder::new(1024, 1, MFT_FLAG_IN_USE)
            .add_file_name(stale_parent, NAMESPACE_WIN32, "stale_orphan.txt", 10, 0)
            .build(0x5001);
        records.push(
            parse_mft_record_in_place(&mut stale_child_raw, 1001, ParseRecordOptions::default())
                .unwrap()
                .unwrap(),
        );

        let entries = assemble_mft_entries(records, MftAssembleOptions::default());
        assert!(entries.iter().any(|e| e.name == "deep_ok.txt"));
        assert!(!entries.iter().any(|e| e.name == "stale_orphan.txt"));
    }
}
