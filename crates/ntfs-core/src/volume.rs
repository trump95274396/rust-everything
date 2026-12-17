use crate::error::{NtfsError, Result};
use crate::mft::{
    ATTR_DATA, DataRun, FileRef, MFT_RECORD_MFT, MftAssembleOptions, MftEntry, ParseRecordOptions,
    ParsedMftRecord, assemble_mft_entries, parse_mft_record_in_place,
};
use crate::usn::{UsnRecord, parse_usn_buffer, reason};
use std::time::Instant;

/// Persistent identity metadata for an NTFS volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeIdentity {
    /// Normalized mount root without trailing slash, e.g. `"C:"`.
    pub mount_point: String,
    /// Win32 device path, e.g. `"\\\\.\\C:"`.
    pub device_path: String,
    /// Persistent Windows volume GUID path, e.g. `"\\\\?\\Volume{...}\\"`.
    pub volume_guid: String,
    /// Volume label (may be empty).
    pub label: String,
    /// Volume serial number reported by `GetVolumeInformationW`.
    pub serial_number: u32,
}

/// Core geometry returned by `FSCTL_GET_NTFS_VOLUME_DATA`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtfsVolumeData {
    pub bytes_per_sector: u32,
    pub bytes_per_cluster: u32,
    pub bytes_per_file_record_segment: u32,
    pub mft_start_lcn: u64,
    pub mft_valid_data_length: u64,
    pub total_clusters: u64,
}

/// Snapshot of the volume's USN Journal metadata (`FSCTL_QUERY_USN_JOURNAL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsnJournalInfo {
    pub usn_journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
    pub max_usn: i64,
}

/// Performance & completeness metrics for a single `$MFT` scan.
#[derive(Debug, Clone, Copy, Default)]
pub struct MftScanStats {
    pub mft_extents: usize,
    pub mft_bytes_read: u64,
    pub total_records_visited: u64,
    pub in_use_records: u64,
    pub fixup_errors: u64,
    pub emitted_entries: usize,
    pub elapsed_ms: f64,
}

/// Complete output of a raw `$MFT` volume scan.
#[derive(Debug)]
pub struct MftScanResult {
    pub identity: VolumeIdentity,
    pub volume_data: NtfsVolumeData,
    /// USN Journal anchor captured **before** scanning `$MFT` so no concurrent mutations are lost.
    pub usn_anchor: Option<UsnJournalInfo>,
    pub entries: Vec<MftEntry>,
    pub stats: MftScanStats,
}

/// Normalizes inputs like `"c"`, `"C:"`, `"C:\\"`, `"\\\\.\\C:"` into `("C:", "\\\\.\\C:", "C:\\")`.
pub fn normalize_drive_letter(input: &str) -> Result<(String, String, String)> {
    let trimmed = input.trim();
    let stripped = trimmed
        .strip_prefix(r"\\.\")
        .or_else(|| trimmed.strip_prefix(r"\\?\"))
        .unwrap_or(trimmed)
        .trim_end_matches(['\\', '/']);

    let bytes = stripped.as_bytes();
    let letter = match bytes {
        [ch] if ch.is_ascii_alphabetic() => (*ch as char).to_ascii_uppercase(),
        [ch, b':'] if ch.is_ascii_alphabetic() => (*ch as char).to_ascii_uppercase(),
        _ => {
            return Err(NtfsError::Win32 {
                op: "normalize_drive_letter",
                code: 87,
                message: format!("unsupported volume specifier '{input}' (expected e.g. C:)"),
            });
        }
    };

    Ok((
        format!("{letter}:"),
        format!(r"\\.\{letter}:"),
        format!(r"{letter}:\"),
    ))
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use rayon::prelude::*;
    use std::ffi::c_void;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_INVALID_PARAMETER,
        ERROR_IO_PENDING, ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED,
        ERROR_JOURNAL_NOT_ACTIVE, ERROR_OPERATION_ABORTED, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetLogicalDriveStringsW,
        GetVolumeInformationW, GetVolumeNameForVolumeMountPointW, OPEN_EXISTING, ReadFile,
        SetFilePointerEx, FILE_BEGIN,
    };
    use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Ioctl::{
        FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_FILE_RECORD, FSCTL_GET_NTFS_VOLUME_DATA,
        FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
        NTFS_FILE_RECORD_INPUT_BUFFER, NTFS_FILE_RECORD_OUTPUT_BUFFER, NTFS_VOLUME_DATA_BUFFER,
        READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
    };
    use windows::core::PCWSTR;

    /// Read chunk size for sequential `$MFT` extent reads (4 MiB).
    const MFT_READ_CHUNK_BYTES: usize = 4 * 1024 * 1024;
    /// Buffer size for `FSCTL_READ_USN_JOURNAL` and `FSCTL_ENUM_USN_DATA`.
    const USN_IO_BUFFER_BYTES: usize = 64 * 1024;

    /// RAII Win32 `HANDLE` wrapper.
    pub(crate) struct OwnedHandle(HANDLE);

    // SAFETY: Win32 volume and event handles can safely be sent across threads when access is synchronized.
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl OwnedHandle {
        fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is an exclusively owned Win32 kernel handle.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    /// Thread-safe handle used to wake and cleanly stop an overlapped `watch_usn_journal` loop.
    #[derive(Clone)]
    pub struct UsnCancelHandle {
        event: Arc<OwnedHandle>,
        cancelled: Arc<AtomicBool>,
    }

    impl UsnCancelHandle {
        pub fn new() -> Result<Self> {
            // SAFETY: Creates a manual-reset, initially non-signaled Win32 event object.
            let handle = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|e| map_win_err("CreateEventW", e, ""))?;
            Ok(Self {
                event: Arc::new(OwnedHandle(handle)),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
        }

        pub fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
            // SAFETY: Event handle is owned by `Arc<OwnedHandle>` for the lifetime of `self`.
            let _ = unsafe { SetEvent(self.event.raw()) };
        }

        pub fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }

        fn event_handle(&self) -> HANDLE {
            self.event.raw()
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn win32_code(err: &windows::core::Error) -> u32 {
        // HRESULT_FROM_WIN32 embeds the 16-bit Win32 error in the lower word when facility is 7.
        let hr = err.code().0 as u32;
        if (hr & 0xFFFF_0000) == 0x8007_0000 {
            hr & 0xFFFF
        } else {
            hr
        }
    }

    fn map_win_err(op: &'static str, err: windows::core::Error, volume: &str) -> NtfsError {
        let code = win32_code(&err);
        if code == ERROR_ACCESS_DENIED.0 {
            return NtfsError::AccessDenied {
                volume: volume.to_string(),
            };
        }
        if code == ERROR_JOURNAL_NOT_ACTIVE.0 {
            return NtfsError::JournalNotActive {
                volume: volume.to_string(),
            };
        }
        if code == ERROR_JOURNAL_ENTRY_DELETED.0 || code == ERROR_JOURNAL_DELETE_IN_PROGRESS.0 {
            return NtfsError::JournalReset {
                volume: volume.to_string(),
            };
        }
        NtfsError::Win32 {
            op,
            code,
            message: err.message(),
        }
    }

    /// Queries volume metadata and verifies the drive uses NTFS.
    pub fn inspect_volume(input: &str) -> Result<VolumeIdentity> {
        let (mount_point, device_path, root_path) = normalize_drive_letter(input)?;
        let root_w = to_wide_null(&root_path);

        let mut label_buf = [0u16; 261];
        let mut fs_buf = [0u16; 64];
        let mut serial_number: u32 = 0;

        // SAFETY: Output buffers are valid writable UTF-16 slices with lengths matching parameters.
        unsafe {
            GetVolumeInformationW(
                PCWSTR(root_w.as_ptr()),
                Some(&mut label_buf),
                Some(&mut serial_number),
                None,
                None,
                Some(&mut fs_buf),
            )
        }
        .map_err(|e| map_win_err("GetVolumeInformationW", e, &mount_point))?;

        let fs_len = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
        let fs_name = String::from_utf16_lossy(&fs_buf[..fs_len]);
        if !fs_name.eq_ignore_ascii_case("NTFS") {
            return Err(NtfsError::NotNtfs {
                volume: mount_point,
                fs_name,
            });
        }

        let label_len = label_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(label_buf.len());
        let label = String::from_utf16_lossy(&label_buf[..label_len]);

        let mut guid_buf = [0u16; 64];
        // SAFETY: `guid_buf` is a writable UTF-16 buffer for volume GUID mount point.
        let volume_guid = match unsafe {
            GetVolumeNameForVolumeMountPointW(PCWSTR(root_w.as_ptr()), &mut guid_buf)
        } {
            Ok(()) => {
                let len = guid_buf
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(guid_buf.len());
                String::from_utf16_lossy(&guid_buf[..len])
            }
            Err(_) => format!("serial:{serial_number:08x}"),
        };

        Ok(VolumeIdentity {
            mount_point,
            device_path,
            volume_guid,
            label,
            serial_number,
        })
    }

    /// Discovers all mounted local NTFS volumes on this machine.
    pub fn enumerate_ntfs_volumes() -> Result<Vec<VolumeIdentity>> {
        let mut buf = [0u16; 512];
        // SAFETY: `buf` is a valid writable buffer for multi-string logical drive list.
        let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
        if len == 0 {
            return Ok(Vec::new());
        }

        let mut volumes = Vec::new();
        for slice in buf[..len.min(buf.len())].split(|&c| c == 0) {
            if slice.is_empty() {
                continue;
            }
            let root = String::from_utf16_lossy(slice);
            if let Ok(id) = inspect_volume(&root) {
                volumes.push(id);
            }
        }
        Ok(volumes)
    }

    /// Open handle to a local NTFS volume supporting raw `$MFT` reads, `FSCTL_ENUM_USN_DATA`,
    /// targeted FRN reads, and non-blocking / overlapped USN Journal monitoring.
    pub struct NtfsVolume {
        identity: VolumeIdentity,
        handle: OwnedHandle,
    }

    impl NtfsVolume {
        /// Opens a synchronous handle to an NTFS volume (requires Administrator or SYSTEM privilege).
        pub fn open(drive: &str) -> Result<Self> {
            let identity = inspect_volume(drive)?;
            let handle = Self::open_raw_handle(&identity.device_path, false, &identity.mount_point)?;
            Ok(Self { identity, handle })
        }

        fn open_raw_handle(
            device_path: &str,
            overlapped: bool,
            mount_point: &str,
        ) -> Result<OwnedHandle> {
            let path_w = to_wide_null(device_path);
            let flags = if overlapped {
                FILE_FLAG_OVERLAPPED
            } else {
                FILE_ATTRIBUTE_NORMAL
            };
            // SAFETY: Valid null-terminated UTF-16 device path and standard read-only sharing flags.
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(path_w.as_ptr()),
                    FILE_GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    None,
                    OPEN_EXISTING,
                    flags,
                    None,
                )
            }
            .map_err(|e| map_win_err("CreateFileW", e, mount_point))?;

            Ok(OwnedHandle(handle))
        }

        pub fn identity(&self) -> &VolumeIdentity {
            &self.identity
        }

        /// Queries `FSCTL_GET_NTFS_VOLUME_DATA`.
        pub fn volume_data(&self) -> Result<NtfsVolumeData> {
            let mut out = NTFS_VOLUME_DATA_BUFFER::default();
            let mut returned: u32 = 0;

            // SAFETY: `out` is sized accurately via `size_of::<NTFS_VOLUME_DATA_BUFFER>()`.
            unsafe {
                DeviceIoControl(
                    self.handle.raw(),
                    FSCTL_GET_NTFS_VOLUME_DATA,
                    None,
                    0,
                    Some(&mut out as *mut _ as *mut c_void),
                    size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|e| {
                map_win_err("FSCTL_GET_NTFS_VOLUME_DATA", e, &self.identity.mount_point)
            })?;

            Ok(NtfsVolumeData {
                bytes_per_sector: out.BytesPerSector,
                bytes_per_cluster: out.BytesPerCluster,
                bytes_per_file_record_segment: out.BytesPerFileRecordSegment,
                mft_start_lcn: out.MftStartLcn as u64,
                mft_valid_data_length: out.MftValidDataLength as u64,
                total_clusters: out.TotalClusters as u64,
            })
        }

        /// Queries `FSCTL_QUERY_USN_JOURNAL`.
        pub fn query_usn_journal(&self) -> Result<UsnJournalInfo> {
            let mut out = USN_JOURNAL_DATA_V0::default();
            let mut returned: u32 = 0;

            // SAFETY: `out` matches `FSCTL_QUERY_USN_JOURNAL` output buffer structure.
            unsafe {
                DeviceIoControl(
                    self.handle.raw(),
                    FSCTL_QUERY_USN_JOURNAL,
                    None,
                    0,
                    Some(&mut out as *mut _ as *mut c_void),
                    size_of::<USN_JOURNAL_DATA_V0>() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|e| map_win_err("FSCTL_QUERY_USN_JOURNAL", e, &self.identity.mount_point))?;

            Ok(UsnJournalInfo {
                usn_journal_id: out.UsnJournalID,
                first_usn: out.FirstUsn,
                next_usn: out.NextUsn,
                lowest_valid_usn: out.LowestValidUsn,
                max_usn: out.MaxUsn,
            })
        }

        /// Reads a single MFT record via kernel `FSCTL_GET_NTFS_FILE_RECORD`.
        /// Useful for resolving fragmented Record 0 `$ATTRIBUTE_LIST` extensions and `HARD_LINK_CHANGE`.
        pub fn read_file_record(
            &self,
            record_index: u64,
            record_size: usize,
            options: ParseRecordOptions,
        ) -> Result<Option<ParsedMftRecord>> {
            let input = NTFS_FILE_RECORD_INPUT_BUFFER {
                FileReferenceNumber: record_index as i64,
            };
            let header_size = 12usize; // FileReferenceNumber (8) + FileRecordLength (4)
            let mut out_buf = vec![0u8; header_size + record_size + 64];
            let mut returned: u32 = 0;

            // SAFETY: Input/output buffers are valid and properly sized for `FSCTL_GET_NTFS_FILE_RECORD`.
            unsafe {
                DeviceIoControl(
                    self.handle.raw(),
                    FSCTL_GET_NTFS_FILE_RECORD,
                    Some(&input as *const _ as *const c_void),
                    size_of::<NTFS_FILE_RECORD_INPUT_BUFFER>() as u32,
                    Some(out_buf.as_mut_ptr() as *mut c_void),
                    out_buf.len() as u32,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|e| {
                map_win_err("FSCTL_GET_NTFS_FILE_RECORD", e, &self.identity.mount_point)
            })?;

            if (returned as usize) < size_of::<NTFS_FILE_RECORD_OUTPUT_BUFFER>() {
                return Ok(None);
            }

            let actual_frn = i64::from_le_bytes(out_buf[0..8].try_into().unwrap()) as u64;
            let actual_idx = FileRef(actual_frn).record_index();
            if actual_idx != record_index {
                // Kernel returns the next lower in-use record if `record_index` is unallocated.
                return Ok(None);
            }
            let rec_len = u32::from_le_bytes(out_buf[8..12].try_into().unwrap()) as usize;
            if 12 + rec_len > out_buf.len() || rec_len < 48 {
                return Ok(None);
            }

            parse_mft_record_in_place(&mut out_buf[12..12 + rec_len], actual_idx, options)
        }

        /// Reads a single file's full authoritative `MftEntry` set (including hard links and extension records)
        /// by querying `FSCTL_GET_NTFS_FILE_RECORD` — ideal for syncing `USN_REASON_HARD_LINK_CHANGE`.
        pub fn sync_single_file_entries(
            &self,
            record_index: u64,
            record_size: usize,
            assemble_options: MftAssembleOptions,
        ) -> Result<Vec<MftEntry>> {
            let Some(base) = self.read_file_record(
                record_index,
                record_size,
                ParseRecordOptions {
                    capture_data_runs: false,
                    capture_attr_list: true,
                },
            )? else {
                return Ok(Vec::new());
            };

            let mut ext_indices: Vec<u64> = base
                .attr_list
                .iter()
                .map(|e| e.mft_ref.record_index())
                .filter(|&idx| idx != record_index)
                .collect();
            ext_indices.sort_unstable();
            ext_indices.dedup();

            let mut all = vec![base];
            for ext_idx in ext_indices {
                if let Ok(Some(ext)) =
                    self.read_file_record(ext_idx, record_size, ParseRecordOptions::default())
                {
                    all.push(ext);
                }
            }

            Ok(assemble_mft_entries(all, assemble_options))
        }

        /// Reads raw sector-aligned bytes from the volume at `byte_offset`.
        fn read_exact_at(&self, byte_offset: u64, buf: &mut [u8]) -> Result<usize> {
            // SAFETY: `SetFilePointerEx` moves volume read cursor to sector-aligned byte offset.
            unsafe { SetFilePointerEx(self.handle.raw(), byte_offset as i64, None, FILE_BEGIN) }
                .map_err(|e| map_win_err("SetFilePointerEx", e, &self.identity.mount_point))?;

            let mut total_read = 0usize;
            while total_read < buf.len() {
                let mut bytes_read: u32 = 0;
                // SAFETY: Subslice is valid writable memory; handle is open for synchronous read.
                unsafe {
                    ReadFile(
                        self.handle.raw(),
                        Some(&mut buf[total_read..]),
                        Some(&mut bytes_read),
                        None,
                    )
                }
                .map_err(|e| map_win_err("ReadFile", e, &self.identity.mount_point))?;

                if bytes_read == 0 {
                    break;
                }
                total_read += bytes_read as usize;
            }
            Ok(total_read)
        }

        /// Extracts the complete ordered list of `$MFT` Data Runs from Record 0 (and any `$ATTRIBUTE_LIST` extensions).
        fn read_mft_data_runs(&self, vol: &NtfsVolumeData) -> Result<Vec<DataRun>> {
            let record_size = vol.bytes_per_file_record_segment as usize;
            let sector_size = (vol.bytes_per_sector as usize).max(512);
            let read_len = record_size.div_ceil(sector_size) * sector_size;
            let mut rec0_buf = vec![0u8; read_len];

            let rec0_offset = vol.mft_start_lcn * (vol.bytes_per_cluster as u64);
            let got = self.read_exact_at(rec0_offset, &mut rec0_buf)?;
            if got < record_size {
                return Err(NtfsError::InvalidMftRecord("short read on MFT Record 0"));
            }

            let rec0 = parse_mft_record_in_place(
                &mut rec0_buf[..record_size],
                MFT_RECORD_MFT,
                ParseRecordOptions {
                    capture_data_runs: true,
                    capture_attr_list: true,
                },
            )?
            .ok_or(NtfsError::InvalidMftRecord("MFT Record 0 is not in-use"))?;

            let mut run_segments: Vec<(u64, Vec<DataRun>)> = Vec::new();
            if !rec0.unnamed_data_runs.is_empty() {
                run_segments.push((rec0.unnamed_data_lowest_vcn, rec0.unnamed_data_runs));
            }

            // If `$MFT` is severely fragmented, its `$DATA` extents may spill into extension records listed in `$ATTRIBUTE_LIST`.
            let mut ext_records: Vec<u64> = rec0
                .attr_list
                .iter()
                .filter(|e| {
                    e.attr_type == ATTR_DATA
                        && e.name_len == 0
                        && e.mft_ref.record_index() != MFT_RECORD_MFT
                })
                .map(|e| e.mft_ref.record_index())
                .collect();
            ext_records.sort_unstable();
            ext_records.dedup();

            for ext_idx in ext_records {
                if let Some(ext) = self.read_file_record(
                    ext_idx,
                    record_size,
                    ParseRecordOptions {
                        capture_data_runs: true,
                        capture_attr_list: false,
                    },
                )? && !ext.unnamed_data_runs.is_empty()
                {
                    run_segments.push((ext.unnamed_data_lowest_vcn, ext.unnamed_data_runs));
                }
            }

            run_segments.sort_by_key(|(vcn, _)| *vcn);
            let runs: Vec<DataRun> = run_segments
                .into_iter()
                .flat_map(|(_, seg)| seg)
                .collect();

            if runs.is_empty() {
                // Fallback if Record 0 had an unusual layout: assume single contiguous run from MftStartLcn.
                let clusters = vol
                    .mft_valid_data_length
                    .div_ceil(vol.bytes_per_cluster as u64);
                return Ok(vec![DataRun {
                    lcn: Some(vol.mft_start_lcn),
                    cluster_count: clusters,
                }]);
            }

            Ok(runs)
        }

        /// Performs a full high-speed raw `$MFT` scan using chunked disk reads and Rayon parallel record parsing.
        pub fn scan_mft_raw(&self, assemble_options: MftAssembleOptions) -> Result<MftScanResult> {
            let started = Instant::now();

            // 1. Anchor USN Journal BEFORE reading `$MFT` so mutations during the scan can be replayed cleanly.
            let usn_anchor = match self.query_usn_journal() {
                Ok(info) => Some(info),
                Err(NtfsError::JournalNotActive { .. }) => None,
                Err(err) => return Err(err),
            };

            // 2. Read NTFS volume geometry and Record 0 `$MFT` Data Runs.
            let vol = self.volume_data()?;
            let record_size = vol.bytes_per_file_record_segment as usize;
            let cluster_size = vol.bytes_per_cluster as u64;
            let sector_size = (vol.bytes_per_sector as usize).max(512);
            let runs = self.read_mft_data_runs(&vol)?;

            let chunk_aligned = ((MFT_READ_CHUNK_BYTES / record_size).max(1) * record_size)
                .div_ceil(sector_size)
                * sector_size;
            let mut io_buf = vec![0u8; chunk_aligned];
            let mut carry: Vec<u8> = Vec::new();

            let mut stats = MftScanStats {
                mft_extents: runs.len(),
                ..Default::default()
            };

            let estimated_records = (vol.mft_valid_data_length / (record_size as u64)) as usize;
            let mut parsed_records: Vec<ParsedMftRecord> = Vec::with_capacity(estimated_records / 2);

            let mut mft_byte_pos: u64 = 0;
            let valid_len = vol.mft_valid_data_length;

            for run in &runs {
                if mft_byte_pos >= valid_len {
                    break;
                }
                let run_bytes_total = run.cluster_count.saturating_mul(cluster_size);
                let run_bytes_to_process = run_bytes_total.min(valid_len - mft_byte_pos);

                let Some(lcn) = run.lcn else {
                    // Sparse run inside `$MFT`: skip without disk I/O.
                    carry.clear();
                    mft_byte_pos += run_bytes_to_process;
                    continue;
                };

                let mut run_offset: u64 = 0;
                while run_offset < run_bytes_to_process {
                    let remaining = (run_bytes_to_process - run_offset) as usize;
                    let raw_to_read = remaining.min(io_buf.len());
                    // Raw volume reads must be a multiple of sector_size.
                    let aligned_to_read = raw_to_read.div_ceil(sector_size) * sector_size;
                    let aligned_to_read = aligned_to_read.min(io_buf.len());

                    let disk_offset = lcn * cluster_size + run_offset;
                    let got = self.read_exact_at(disk_offset, &mut io_buf[..aligned_to_read])?;
                    if got == 0 {
                        break;
                    }
                    let valid_in_buf = got.min(raw_to_read);
                    stats.mft_bytes_read += valid_in_buf as u64;

                    let slice = &mut io_buf[..valid_in_buf];
                    let base_byte_offset = mft_byte_pos + run_offset;

                    // Handle rare case where a record straddles two runs (`cluster_size < record_size`).
                    let parse_start = if !carry.is_empty() {
                        let need = record_size - carry.len();
                        let take = need.min(slice.len());
                        carry.extend_from_slice(&slice[..take]);
                        if carry.len() == record_size {
                            let rec_idx = (base_byte_offset - (record_size - take) as u64)
                                / (record_size as u64);
                            stats.total_records_visited += 1;
                            match parse_mft_record_in_place(
                                &mut carry,
                                rec_idx,
                                ParseRecordOptions::default(),
                            ) {
                                Ok(Some(rec)) => {
                                    stats.in_use_records += 1;
                                    parsed_records.push(rec);
                                }
                                Ok(None) => {}
                                Err(_) => stats.fixup_errors += 1,
                            }
                            carry.clear();
                        }
                        take
                    } else {
                        0
                    };

                    let body = &mut slice[parse_start..];
                    let full_records = body.len() / record_size;
                    let full_bytes = full_records * record_size;
                    let first_rec_idx =
                        (base_byte_offset + parse_start as u64) / (record_size as u64);

                    if full_records > 0 {
                        let (chunk_parsed, chunk_fixup_errs): (Vec<ParsedMftRecord>, u64) = body
                            [..full_bytes]
                            .par_chunks_mut(record_size)
                            .enumerate()
                            .fold(
                                || (Vec::new(), 0u64),
                                |(mut acc, mut errs), (i, rec_buf)| {
                                    let rec_idx = first_rec_idx + i as u64;
                                    match parse_mft_record_in_place(
                                        rec_buf,
                                        rec_idx,
                                        ParseRecordOptions::default(),
                                    ) {
                                        Ok(Some(rec)) => acc.push(rec),
                                        Ok(None) => {}
                                        Err(_) => errs += 1,
                                    }
                                    (acc, errs)
                                },
                            )
                            .reduce(
                                || (Vec::new(), 0u64),
                                |(mut a, e1), (mut b, e2)| {
                                    a.append(&mut b);
                                    (a, e1 + e2)
                                },
                            );

                        stats.total_records_visited += full_records as u64;
                        stats.in_use_records += chunk_parsed.len() as u64;
                        stats.fixup_errors += chunk_fixup_errs;
                        parsed_records.extend(chunk_parsed);
                    }

                    if full_bytes < body.len() {
                        carry.extend_from_slice(&body[full_bytes..]);
                    }

                    run_offset += valid_in_buf as u64;
                }

                mft_byte_pos += run_bytes_to_process;
            }

            let entries = assemble_mft_entries(parsed_records, assemble_options);
            stats.emitted_entries = entries.len();
            stats.elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            tracing::debug!(
                volume = %self.identity.mount_point,
                extents = stats.mft_extents,
                records = stats.total_records_visited,
                entries = stats.emitted_entries,
                elapsed_ms = stats.elapsed_ms,
                "raw $MFT scan finished"
            );

            Ok(MftScanResult {
                identity: self.identity.clone(),
                volume_data: vol,
                usn_anchor,
                entries,
                stats,
            })
        }

        /// Enumerates all file entries via kernel `FSCTL_ENUM_USN_DATA`.
        /// Used as ground-truth reference in `app-cli verify` and as fallback.
        pub fn enum_usn_data(&self) -> Result<Vec<UsnRecord>> {
            let mut enum_data = MFT_ENUM_DATA_V0 {
                StartFileReferenceNumber: 0,
                LowUsn: 0,
                HighUsn: i64::MAX,
            };

            let mut buf = vec![0u8; USN_IO_BUFFER_BYTES];
            let mut all = Vec::new();

            loop {
                let mut returned: u32 = 0;
                // SAFETY: `enum_data` and `buf` match `FSCTL_ENUM_USN_DATA` contract.
                let res = unsafe {
                    DeviceIoControl(
                        self.handle.raw(),
                        FSCTL_ENUM_USN_DATA,
                        Some(&enum_data as *const _ as *const c_void),
                        size_of::<MFT_ENUM_DATA_V0>() as u32,
                        Some(buf.as_mut_ptr() as *mut c_void),
                        buf.len() as u32,
                        Some(&mut returned),
                        None,
                    )
                };

                match res {
                    Ok(()) => {
                        if (returned as usize) <= 8 {
                            break;
                        }
                        let (next_frn, records) = parse_usn_buffer(&buf[..returned as usize])?;
                        all.extend(records);
                        enum_data.StartFileReferenceNumber = next_frn as u64;
                    }
                    Err(e) if win32_code(&e) == ERROR_HANDLE_EOF.0 => break,
                    Err(e) => {
                        return Err(map_win_err(
                            "FSCTL_ENUM_USN_DATA",
                            e,
                            &self.identity.mount_point,
                        ));
                    }
                }
            }

            Ok(all)
        }

        /// Non-blocking drain of all USN records from `start_usn` up to the current journal head.
        pub fn read_usn_delta(
            &self,
            usn_journal_id: u64,
            mut start_usn: i64,
        ) -> Result<(i64, Vec<UsnRecord>)> {
            let mut buf = vec![0u8; USN_IO_BUFFER_BYTES];
            let mut all = Vec::new();

            loop {
                let read_data = READ_USN_JOURNAL_DATA_V0 {
                    StartUsn: start_usn,
                    ReasonMask: reason::DEFAULT_WATCH_MASK,
                    ReturnOnlyOnClose: 0,
                    Timeout: 0,
                    BytesToWaitFor: 0,
                    UsnJournalID: usn_journal_id,
                };
                let mut returned: u32 = 0;

                // SAFETY: Input/output buffers match `FSCTL_READ_USN_JOURNAL` contract.
                let res = unsafe {
                    DeviceIoControl(
                        self.handle.raw(),
                        FSCTL_READ_USN_JOURNAL,
                        Some(&read_data as *const _ as *const c_void),
                        size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                        Some(buf.as_mut_ptr() as *mut c_void),
                        buf.len() as u32,
                        Some(&mut returned),
                        None,
                    )
                };

                match res {
                    Ok(()) => {
                        if (returned as usize) < 8 {
                            break;
                        }
                        let (next_usn, records) = parse_usn_buffer(&buf[..returned as usize])?;
                        let empty = records.is_empty();
                        all.extend(records);
                        start_usn = next_usn;
                        if empty {
                            break;
                        }
                    }
                    Err(e) => {
                        let code = win32_code(&e);
                        if code == ERROR_INVALID_PARAMETER.0 {
                            return Err(NtfsError::JournalReset {
                                volume: self.identity.mount_point.clone(),
                            });
                        }
                        return Err(map_win_err(
                            "FSCTL_READ_USN_JOURNAL",
                            e,
                            &self.identity.mount_point,
                        ));
                    }
                }
            }

            Ok((start_usn, all))
        }

        /// Zero-CPU blocking USN Journal watcher using `FILE_FLAG_OVERLAPPED` + cancel event.
        ///
        /// Invokes `on_batch(next_usn, records)` whenever new filesystem changes arrive,
        /// and exits cleanly with `Ok(last_usn)` as soon as `cancel.cancel()` is signaled.
        pub fn watch_usn_journal<F>(
            &self,
            usn_journal_id: u64,
            mut start_usn: i64,
            cancel: UsnCancelHandle,
            mut on_batch: F,
        ) -> Result<i64>
        where
            F: FnMut(i64, Vec<UsnRecord>),
        {
            let overlapped_handle =
                Self::open_raw_handle(&self.identity.device_path, true, &self.identity.mount_point)?;
            // SAFETY: Creates manual-reset event used for overlapped I/O completion.
            let io_event_raw = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|e| map_win_err("CreateEventW", e, &self.identity.mount_point))?;
            let io_event = OwnedHandle(io_event_raw);

            let mut buf = vec![0u8; USN_IO_BUFFER_BYTES];

            while !cancel.is_cancelled() {
                // SAFETY: Resets `io_event` before starting next overlapped I/O request.
                let _ = unsafe { ResetEvent(io_event.raw()) };

                let read_data = READ_USN_JOURNAL_DATA_V0 {
                    StartUsn: start_usn,
                    ReasonMask: reason::DEFAULT_WATCH_MASK,
                    ReturnOnlyOnClose: 0,
                    Timeout: 0,
                    BytesToWaitFor: 1,
                    UsnJournalID: usn_journal_id,
                };
                let mut overlapped = OVERLAPPED {
                    hEvent: io_event.raw(),
                    ..Default::default()
                };
                let mut returned: u32 = 0;

                // SAFETY: `read_data`, `buf`, and `overlapped` remain pinned on stack until I/O finishes or is canceled.
                let io_res = unsafe {
                    DeviceIoControl(
                        overlapped_handle.raw(),
                        FSCTL_READ_USN_JOURNAL,
                        Some(&read_data as *const _ as *const c_void),
                        size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                        Some(buf.as_mut_ptr() as *mut c_void),
                        buf.len() as u32,
                        Some(&mut returned),
                        Some(&mut overlapped),
                    )
                };

                let bytes_ready = match io_res {
                    Ok(()) => returned as usize,
                    Err(e) if win32_code(&e) == ERROR_IO_PENDING.0 => {
                        let handles = [io_event.raw(), cancel.event_handle()];
                        // SAFETY: Both event handles remain valid for the duration of `WaitForMultipleObjects`.
                        let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
                        if wait == WAIT_OBJECT_0 {
                            let mut transferred: u32 = 0;
                            // SAFETY: `io_event` signaled completion; retrieve final transfer count.
                            let res = unsafe {
                                GetOverlappedResult(
                                    overlapped_handle.raw(),
                                    &overlapped,
                                    &mut transferred,
                                    false,
                                )
                            };
                            match res {
                                Ok(()) => transferred as usize,
                                Err(err) if win32_code(&err) == ERROR_OPERATION_ABORTED.0 => break,
                                Err(err) => {
                                    let code = win32_code(&err);
                                    if code == ERROR_INVALID_PARAMETER.0 {
                                        return Err(NtfsError::JournalReset {
                                            volume: self.identity.mount_point.clone(),
                                        });
                                    }
                                    return Err(map_win_err(
                                        "GetOverlappedResult(USN)",
                                        err,
                                        &self.identity.mount_point,
                                    ));
                                }
                            }
                        } else {
                            // Cancel event signaled: cancel in-flight overlapped IRP and wait for kernel unwind
                            // BEFORE `buf` and `overlapped` drop off the stack!
                            // SAFETY: Cancels pending IRP tied to `overlapped`, then blocks until kernel releases buffers.
                            unsafe {
                                let _ = CancelIoEx(overlapped_handle.raw(), Some(&overlapped));
                                let mut ignored: u32 = 0;
                                let _ = GetOverlappedResult(
                                    overlapped_handle.raw(),
                                    &overlapped,
                                    &mut ignored,
                                    true,
                                );
                            }
                            break;
                        }
                    }
                    Err(e) => {
                        let code = win32_code(&e);
                        if code == ERROR_INVALID_PARAMETER.0 {
                            return Err(NtfsError::JournalReset {
                                volume: self.identity.mount_point.clone(),
                            });
                        }
                        return Err(map_win_err(
                            "FSCTL_READ_USN_JOURNAL(overlapped)",
                            e,
                            &self.identity.mount_point,
                        ));
                    }
                };

                if bytes_ready >= 8 {
                    let (next_usn, records) = parse_usn_buffer(&buf[..bytes_ready])?;
                    start_usn = next_usn;
                    if !records.is_empty() {
                        on_batch(next_usn, records);
                    }
                }
            }

            Ok(start_usn)
        }
    }
}

#[cfg(windows)]
pub use win_impl::{NtfsVolume, UsnCancelHandle, enumerate_ntfs_volumes, inspect_volume};

#[cfg(not(windows))]
mod stub_impl {
    use super::*;

    #[derive(Clone, Default)]
    pub struct UsnCancelHandle;

    impl UsnCancelHandle {
        pub fn new() -> Result<Self> {
            Ok(Self)
        }
        pub fn cancel(&self) {}
        pub fn is_cancelled(&self) -> bool {
            true
        }
    }

    pub fn enumerate_ntfs_volumes() -> Result<Vec<VolumeIdentity>> {
        Ok(Vec::new())
    }
}

#[cfg(not(windows))]
pub use stub_impl::{UsnCancelHandle, enumerate_ntfs_volumes};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_drive_letter() {
        assert_eq!(
            normalize_drive_letter("c").unwrap(),
            ("C:".into(), r"\\.\C:".into(), r"C:\".into())
        );
        assert_eq!(
            normalize_drive_letter(r"D:\").unwrap(),
            ("D:".into(), r"\\.\D:".into(), r"D:\".into())
        );
        assert_eq!(
            normalize_drive_letter(r"\\.\e:").unwrap(),
            ("E:".into(), r"\\.\E:".into(), r"E:\".into())
        );
        assert!(normalize_drive_letter("12:").is_err());
    }
}
