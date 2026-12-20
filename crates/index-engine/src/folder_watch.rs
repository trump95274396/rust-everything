use crate::error::Result;
use crate::store::VolumeIndex;
use crate::time_util::system_time_to_filetime;
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FILE_ATTR_REPARSE_POINT, FileRef, MFT_RECORD_ROOT,
    MftEntry, UsnCancelHandle, VolumeIdentity,
};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

/// Folder change event produced by Win32 `ReadDirectoryChangesW` (for non-NTFS / custom folder monitoring).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderChange {
    Added(PathBuf),
    Removed(PathBuf),
    Modified(PathBuf),
    Renamed {
        old: PathBuf,
        new: PathBuf,
    },
    /// Kernel change notification buffer overflowed; callers must rescan the watched tree.
    Overflow,
}

/// Converts a normalized `mount_point` into the actual filesystem path passed to `read_dir`.
///
/// On Windows, a bare drive letter like `"C:"` resolves to the process's current working directory
/// on drive C rather than the drive root — so bare drive roots MUST append a trailing `\` (`"C:\"`).
pub(crate) fn scan_root_dir_path(mount_point: &str) -> PathBuf {
    let b = mount_point.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        PathBuf::from(format!("{mount_point}\\"))
    } else {
        PathBuf::from(mount_point)
    }
}

#[cfg(windows)]
fn extract_win32_file_attributes(meta: &std::fs::Metadata, is_dir: bool, is_symlink: bool) -> u32 {
    use std::os::windows::fs::MetadataExt;
    let mut attrs = meta.file_attributes();
    if is_dir {
        attrs |= FILE_ATTR_DIRECTORY;
    }
    if is_symlink {
        attrs |= FILE_ATTR_REPARSE_POINT;
    }
    attrs
}

#[cfg(not(windows))]
fn extract_win32_file_attributes(_meta: &std::fs::Metadata, is_dir: bool, is_symlink: bool) -> u32 {
    let mut attrs = if is_dir {
        FILE_ATTR_DIRECTORY
    } else {
        FILE_ATTR_ARCHIVE
    };
    if is_symlink {
        attrs |= FILE_ATTR_REPARSE_POINT;
    }
    attrs
}

fn canonical_folder_mount_point(root: &Path) -> String {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root_str = strip_verbatim_prefix(&canonical.to_string_lossy());
    root_str.trim_end_matches(['\\', '/']).to_string()
}

/// Computes the canonical `"folder:<mount_point>"` volume GUID matching [`scan_directory_tree`].
pub fn folder_volume_guid(root: &Path) -> String {
    format!("folder:{}", canonical_folder_mount_point(root))
}

/// Scans an arbitrary directory tree (non-NTFS volumes, network shares, or non-elevated user folders)
/// and builds a standard [`VolumeIndex`] compatible with all search, sort, and snapshot APIs.
pub fn scan_directory_tree(
    root: &Path,
    volume_id: u8,
    max_entries: Option<usize>,
) -> Result<VolumeIndex> {
    let mount_point = canonical_folder_mount_point(root);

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
    queue.push_back((scan_root_dir_path(&mount_point), MFT_RECORD_ROOT));

    'bfs: while let Some((dir_path, parent_frn)) = queue.pop_front() {
        if let Some(cap) = max_entries
            && entries.len() >= cap
        {
            break 'bfs;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir_path) else {
            continue;
        };

        for entry_res in read_dir {
            if let Some(cap) = max_entries
                && entries.len() >= cap
            {
                break 'bfs;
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

            let fallback_attrs = if is_dir {
                FILE_ATTR_DIRECTORY
            } else {
                FILE_ATTR_ARCHIVE
            } | if is_symlink {
                FILE_ATTR_REPARSE_POINT
            } else {
                0
            };

            let (size, mtime, ctime, file_attributes) = match entry.metadata() {
                Ok(meta) => {
                    let sz = if is_dir { 0 } else { meta.len() };
                    let mt = meta.modified().map(system_time_to_filetime).unwrap_or(0);
                    let ct = meta.created().map(system_time_to_filetime).unwrap_or(mt);
                    let attrs = extract_win32_file_attributes(&meta, is_dir, is_symlink);
                    (sz, mt, ct, attrs)
                }
                Err(_) => (0, 0, 0, fallback_attrs),
            };

            let frn = next_frn;
            next_frn += 1;

            entries.push(MftEntry {
                file_ref: FileRef::new(frn, 1),
                parent_ref: FileRef::new(parent_frn, 1),
                name,
                is_dir,
                file_attributes,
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

/// Normalizes a watch root path so bare Windows drive letters like `"C:"` become `"C:\"`
/// (avoiding Win32's per-drive CWD resolution and malformed `"C:file.txt"` joined paths).
pub(crate) fn normalize_watch_root(root: &Path) -> PathBuf {
    if let Some(s) = root.to_str() {
        let b = s.as_bytes();
        if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            return PathBuf::from(format!("{s}\\"));
        }
    }
    root.to_path_buf()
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
        CloseHandle, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, HANDLE,
        WAIT_FAILED, WAIT_OBJECT_0,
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
        CreateEventW, INFINITE, ResetEvent, WaitForMultipleObjects,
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

    #[inline]
    fn win32_err_code(e: &windows::core::Error) -> u32 {
        let hr = e.code().0 as u32;
        if (hr & 0xFFFF_0000) == 0x8007_0000 {
            hr & 0xFFFF
        } else {
            hr
        }
    }

    let watch_root = normalize_watch_root(root);
    let path_w: Vec<u16> = watch_root
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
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

    let cancel_event = HANDLE(cancel.raw_event_handle());
    let mut buf = vec![0u8; 64 * 1024];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;

    // Persisted across 64 KiB read packets so split `RENAMED_OLD_NAME` / `RENAMED_NEW_NAME` pairs match.
    let mut pending_old: Option<PathBuf> = None;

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

        match res {
            Ok(()) => {}
            Err(e) if win32_err_code(&e) == ERROR_IO_PENDING.0 => {}
            Err(e) if win32_err_code(&e) == ERROR_NOTIFY_ENUM_DIR.0 => {
                pending_old = None;
                on_batch(vec![FolderChange::Overflow]);
                continue;
            }
            Err(e) if win32_err_code(&e) == ERROR_OPERATION_ABORTED.0 => return Ok(()),
            Err(e) => return Err(std::io::Error::other(e.to_string()).into()),
        }

        let handles = [io_event.0, cancel_event];
        // SAFETY: Both event handles remain valid for the duration of `WaitForMultipleObjects`.
        let wait = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if wait == WAIT_FAILED {
            let err = std::io::Error::last_os_error();
            // SAFETY: Cancel in-flight IRP and wait for kernel release before dropping `buf`.
            unsafe {
                let _ = CancelIoEx(dir_handle.0, Some(&overlapped));
                let mut ignored = 0u32;
                let _ = GetOverlappedResult(dir_handle.0, &overlapped, &mut ignored, true);
            }
            return Err(err.into());
        }
        if wait != WAIT_OBJECT_0 {
            // Cancel handle signaled: abort pending IRP and wait for kernel unwind before `buf` drops.
            // SAFETY: Cancels pending IRP tied to `overlapped`, then blocks until kernel releases buffers.
            unsafe {
                let _ = CancelIoEx(dir_handle.0, Some(&overlapped));
                let mut ignored = 0u32;
                let _ = GetOverlappedResult(dir_handle.0, &overlapped, &mut ignored, true);
            }
            return Ok(());
        }

        let mut transferred = 0u32;
        // SAFETY: `io_event` signaled completion; retrieve final transfer count.
        let ov = unsafe { GetOverlappedResult(dir_handle.0, &overlapped, &mut transferred, false) };
        let bytes = match ov {
            Ok(()) => transferred as usize,
            Err(e) if win32_err_code(&e) == ERROR_OPERATION_ABORTED.0 => return Ok(()),
            Err(e) if win32_err_code(&e) == ERROR_NOTIFY_ENUM_DIR.0 => {
                pending_old = None;
                on_batch(vec![FolderChange::Overflow]);
                continue;
            }
            Err(e) => return Err(std::io::Error::other(e.to_string()).into()),
        };

        if bytes == 0 {
            // Win32 signals notification buffer overflow by completing with 0 bytes transferred.
            pending_old = None;
            on_batch(vec![FolderChange::Overflow]);
            continue;
        }
        if bytes < size_of::<FILE_NOTIFY_INFORMATION>() {
            continue;
        }

        let mut changes = Vec::new();
        let mut offset = 0usize;

        while offset + 12 <= bytes {
            let next_off = u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
            let action = u32::from_le_bytes(buf[offset + 4..offset + 8].try_into().unwrap());
            let name_len =
                u32::from_le_bytes(buf[offset + 8..offset + 12].try_into().unwrap()) as usize;
            let Some(name_start) = offset.checked_add(12) else {
                break;
            };
            let name_end = name_start.saturating_add(name_len).min(bytes);
            let rel = ntfs_core::mft::decode_utf16le(&buf[name_start..name_end]);
            let full = watch_root.join(rel);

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

            if next_off == 0 {
                break;
            }
            let Some(next_pos) = offset.checked_add(next_off) else {
                break;
            };
            if next_pos > bytes {
                break;
            }
            offset = next_pos;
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
        let dir =
            std::env::temp_dir().join(format!("rust-everything-dirscan-{}", std::process::id()));
        let sub = dir.join("sub_folder");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("alpha.txt"), b"hello").unwrap();
        std::fs::write(sub.join("测试.rs"), b"fn main() {}").unwrap();

        let idx = scan_directory_tree(&dir, 0, None).unwrap();
        assert_eq!(idx.live_len(), 4); // root + sub_folder + alpha.txt + 测试.rs

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_scan_root_dir_path_bare_drive_and_max_entries_cap() {
        // Bare drive letter must append trailing backslash so Windows does not resolve CWD.
        assert_eq!(scan_root_dir_path("C:"), PathBuf::from(r"C:\"));
        assert_eq!(scan_root_dir_path("d:"), PathBuf::from(r"d:\"));
        assert_eq!(scan_root_dir_path(r"C:\Users"), PathBuf::from(r"C:\Users"));
        assert_eq!(normalize_watch_root(Path::new("C:")), PathBuf::from(r"C:\"));
        assert_eq!(
            normalize_watch_root(Path::new("C:")).join("file.txt"),
            PathBuf::from(r"C:\file.txt")
        );
        assert_eq!(
            normalize_watch_root(Path::new(r"C:\Users")),
            PathBuf::from(r"C:\Users")
        );

        let dir = std::env::temp_dir().join(format!("re-dirscan-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for i in 0..5 {
            let sub = dir.join(format!("d{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            for j in 0..5 {
                std::fs::write(sub.join(format!("f{j}.txt")), b"x").unwrap();
            }
        }
        let idx = scan_directory_tree(&dir, 0, Some(4)).unwrap();
        assert_eq!(idx.live_len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
