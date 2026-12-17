use crate::error::Result;
use crate::store::VolumeIndex;
use crate::time_util::system_time_to_filetime;
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MFT_RECORD_ROOT, MftEntry, UsnCancelHandle,
    VolumeIdentity,
};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// Folder change event produced by Win32 `ReadDirectoryChangesW` (for non-NTFS / custom folder monitoring).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderChange {
    Added(PathBuf),
    Removed(PathBuf),
    Modified(PathBuf),
    Renamed { old: PathBuf, new: PathBuf },
}

/// Scans an arbitrary directory tree (non-NTFS volumes, network shares, or non-elevated user folders)
/// and builds a standard [`VolumeIndex`] compatible with all search, sort, and snapshot APIs.
pub fn scan_directory_tree(
    root: &Path,
    volume_id: u8,
    max_entries: Option<usize>,
) -> Result<VolumeIndex> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root_str = strip_verbatim_prefix(&canonical.to_string_lossy());
    let mount_point = root_str.trim_end_matches(['\\', '/']).to_string();

    let mut entries = Vec::with_capacity(4096);
    entries.push(MftEntry {
        file_ref: FileRef::new(MFT_RECORD_ROOT, 1),
        parent_ref: FileRef::new(MFT_RECORD_ROOT, 1),
        name: ".".to_string(),
        is_dir: true,
        file_attributes: FILE_ATTR_DIRECTORY,
        size: 0,
        mtime: 0,
        ctime: 0,
    });

    let mut next_frn: u64 = 100;
    let mut queue: VecDeque<(PathBuf, u64)> = VecDeque::new();
    queue.push_back((PathBuf::from(&mount_point), MFT_RECORD_ROOT));

    while let Some((dir_path, parent_frn)) = queue.pop_front() {
        let Ok(read_dir) = std::fs::read_dir(&dir_path) else {
            continue;
        };

        for entry_res in read_dir {
            if let Some(cap) = max_entries
                && entries.len() >= cap
            {
                break;
            }
            let Ok(entry) = entry_res else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let is_dir = ft.is_dir();
            let is_symlink = ft.is_symlink();

            let (size, mtime, ctime) = match entry.metadata() {
                Ok(meta) => {
                    let sz = if is_dir { 0 } else { meta.len() };
                    let mt = meta.modified().map(system_time_to_filetime).unwrap_or(0);
                    let ct = meta.created().map(system_time_to_filetime).unwrap_or(mt);
                    (sz, mt, ct)
                }
                Err(_) => (0, 0, 0),
            };

            let frn = next_frn;
            next_frn += 1;

            entries.push(MftEntry {
                file_ref: FileRef::new(frn, 1),
                parent_ref: FileRef::new(parent_frn, 1),
                name,
                is_dir,
                file_attributes: if is_dir {
                    FILE_ATTR_DIRECTORY
                } else {
                    FILE_ATTR_ARCHIVE
                },
                size,
                mtime,
                ctime,
            });

            // Never recurse into symlinks/junctions to avoid infinite directory cycles.
            if is_dir && !is_symlink {
                queue.push_back((entry.path(), frn));
            }
        }
    }

    let identity = VolumeIdentity {
        mount_point: mount_point.clone(),
        device_path: mount_point.clone(),
        volume_guid: format!("folder:{mount_point}"),
        label: "Folder".to_string(),
        serial_number: crc32fast::hash(mount_point.as_bytes()),
    };

    VolumeIndex::from_mft_entries(identity, None, entries, volume_id)
}

fn strip_verbatim_prefix(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    }
}

/// Watches a directory recursively using overlapped Win32 `ReadDirectoryChangesW` with 0% idle CPU.
#[cfg(windows)]
pub fn watch_directory_changes<F>(
    root: &Path,
    cancel: UsnCancelHandle,
    mut on_batch: F,
) -> Result<()>
where
    F: FnMut(Vec<FolderChange>),
{
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, HANDLE, WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
        FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME,
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING, ReadDirectoryChangesW,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Threading::{
        CreateEventW, ResetEvent, WaitForMultipleObjects,
    };
    use windows::core::PCWSTR;

    struct GuardHandle(HANDLE);
    impl Drop for GuardHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: Exclusively owned handle.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    let path_w: Vec<u16> = root.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: Valid directory path opened with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED`.
    let dir_raw = unsafe {
        CreateFileW(
            PCWSTR(path_w.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|e| std::io::Error::other(e.to_string()))?;
    let dir_handle = GuardHandle(dir_raw);

    // SAFETY: Creates manual-reset event for overlapped directory notification.
    let io_event_raw = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let io_event = GuardHandle(io_event_raw);

    let mut buf = vec![0u8; 64 * 1024];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;

    while !cancel.is_cancelled() {
        // SAFETY: Resets completion event before issuing next overlapped read.
        let _ = unsafe { ResetEvent(io_event.0) };
        let mut overlapped = OVERLAPPED {
            hEvent: io_event.0,
            ..Default::default()
        };
        let mut returned: u32 = 0;

        // SAFETY: `buf` and `overlapped` stay alive on stack until completion or cancellation finishes.
        let res = unsafe {
            ReadDirectoryChangesW(
                dir_handle.0,
                buf.as_mut_ptr() as *mut c_void,
                buf.len() as u32,
                true,
                filter,
                Some(&mut returned),
                Some(&mut overlapped),
                None,
            )
        };

        let bytes = match res {
            Ok(()) => {
                // Poll every 250ms so cancel handle wakes cleanly without requiring access to private event handle.
                loop {
                    if cancel.is_cancelled() {
                        // SAFETY: Cancel in-flight IRP and wait for kernel release before dropping `buf`.
                        unsafe {
                            let _ = CancelIoEx(dir_handle.0, Some(&overlapped));
                            let mut ignored = 0u32;
                            let _ = GetOverlappedResult(dir_handle.0, &overlapped, &mut ignored, true);
                        }
                        return Ok(());
                    }
                    let wait = unsafe { WaitForMultipleObjects(&[io_event.0], false, 250) };
                    if wait == WAIT_OBJECT_0 {
                        let mut transferred = 0u32;
                        let ov = unsafe {
                            GetOverlappedResult(dir_handle.0, &overlapped, &mut transferred, false)
                        };
                        break match ov {
                            Ok(()) => transferred as usize,
                            Err(e) if (e.code().0 as u32 & 0xFFFF) == ERROR_OPERATION_ABORTED.0 => {
                                return Ok(());
                            }
                            Err(_) => 0,
                        };
                    }
                }
            }
            Err(e) if (e.code().0 as u32 & 0xFFFF) == ERROR_IO_PENDING.0 => {
                loop {
                    if cancel.is_cancelled() {
                        unsafe {
                            let _ = CancelIoEx(dir_handle.0, Some(&overlapped));
                            let mut ignored = 0u32;
                            let _ = GetOverlappedResult(dir_handle.0, &overlapped, &mut ignored, true);
                        }
                        return Ok(());
                    }
                    let wait = unsafe { WaitForMultipleObjects(&[io_event.0], false, 250) };
                    if wait == WAIT_OBJECT_0 {
                        let mut transferred = 0u32;
                        let ov = unsafe {
                            GetOverlappedResult(dir_handle.0, &overlapped, &mut transferred, false)
                        };
                        break match ov {
                            Ok(()) => transferred as usize,
                            Err(_) => 0,
                        };
                    }
                }
            }
            Err(e) => return Err(std::io::Error::other(e.to_string()).into()),
        };

        if bytes < size_of::<FILE_NOTIFY_INFORMATION>() {
            continue;
        }

        let mut changes = Vec::new();
        let mut pending_old: Option<PathBuf> = None;
        let mut offset = 0usize;

        while offset + 12 <= bytes {
            let next_off = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
            let action = u32::from_le_bytes(buf[offset + 4..offset + 8].try_into().unwrap());
            let name_len =
                u32::from_le_bytes(buf[offset + 8..offset + 12].try_into().unwrap()) as usize;
            let name_start = offset + 12;
            let name_end = (name_start + name_len).min(bytes);
            let rel = ntfs_core::mft::decode_utf16le(&buf[name_start..name_end]);
            let full = root.join(rel);

            match action {
                a if a == FILE_ACTION_ADDED.0 => changes.push(FolderChange::Added(full)),
                a if a == FILE_ACTION_REMOVED.0 => changes.push(FolderChange::Removed(full)),
                a if a == FILE_ACTION_MODIFIED.0 => changes.push(FolderChange::Modified(full)),
                a if a == FILE_ACTION_RENAMED_OLD_NAME.0 => pending_old = Some(full),
                a if a == FILE_ACTION_RENAMED_NEW_NAME.0 => {
                    if let Some(old) = pending_old.take() {
                        changes.push(FolderChange::Renamed { old, new: full });
                    } else {
                        changes.push(FolderChange::Added(full));
                    }
                }
                _ => {}
            }

            if next_off == 0 || offset + next_off > bytes {
                break;
            }
            offset += next_off;
        }

        if !changes.is_empty() {
            on_batch(changes);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scan_directory_tree_indexes_files_and_dirs() {
        let dir = std::env::temp_dir().join(format!("rust-everything-dirscan-{}", std::process::id()));
        let sub = dir.join("sub_folder");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("alpha.txt"), b"hello").unwrap();
        std::fs::write(sub.join("测试.rs"), b"fn main() {}").unwrap();

        let idx = scan_directory_tree(&dir, 0, None).unwrap();
        assert_eq!(idx.live_len(), 4); // root + sub_folder + alpha.txt + 测试.rs

        let _ = std::fs::remove_dir_all(&dir);
    }
}
