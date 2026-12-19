use index_engine::{ExclusionRules, MultiVolumeEngine};
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Constant-time byte-slice comparison resistant to early-exit timing leaks.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = u8::from(a.len() != b.len());
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Constant-time username + password check (never short-circuits on username mismatch).
pub fn verify_credentials(
    got_user: &str,
    got_pass: &str,
    expected_user: &str,
    expected_pass: &str,
) -> bool {
    let u_ok = constant_time_eq(got_user.as_bytes(), expected_user.as_bytes());
    let p_ok = constant_time_eq(got_pass.as_bytes(), expected_pass.as_bytes());
    u_ok & p_ok
}

/// Bounded concurrency guard for TCP/IPC worker threads.
#[derive(Clone)]
pub struct ConnectionLimiter {
    active: Arc<AtomicUsize>,
    max: usize,
}

pub struct ConnectionPermit {
    active: Arc<AtomicUsize>,
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

impl ConnectionLimiter {
    pub fn new(max: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            max: max.max(1),
        }
    }

    pub fn try_acquire(&self) -> Option<ConnectionPermit> {
        let mut cur = self.active.load(Ordering::Acquire);
        loop {
            if cur >= self.max {
                return None;
            }
            match self.active.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ConnectionPermit {
                        active: Arc::clone(&self.active),
                    });
                }
                Err(next) => cur = next,
            }
        }
    }
}

/// Outcome of reading a single LF-delimited line with a strict upper bound on bytes.
#[derive(Debug, PartialEq, Eq)]
pub enum BoundedLine {
    Eof,
    Line(Vec<u8>),
    TooLong,
}

/// Reads up to `max_bytes` until `b'\n'` without allowing unbounded pre-auth memory allocation
/// or choking on valid non-UTF-8 octets in headers.
pub fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<BoundedLine> {
    let mut buf = Vec::with_capacity(max_bytes.min(256));
    let cap = (max_bytes as u64).saturating_add(1);
    let n = reader.take(cap).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > max_bytes {
        return Ok(BoundedLine::TooLong);
    }
    Ok(BoundedLine::Line(buf))
}

/// Formats Unix seconds (UTC) as RFC 3659 `YYYYMMDDHHMMSS` with real UTC seconds.
pub fn unix_secs_to_mdtm_utc(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let sod = unix_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}")
}

const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Validates a client-supplied Windows local path BEFORE any filesystem call,
/// blocking relative paths, drive-relative paths (`C:foo`), parent traversal (`..`),
/// UNC paths (`\\host\share`), Win32 device/namespace paths (`\\.\...`, `\\?\...`, `\??\...`),
/// ADS colons, and control characters.
pub fn validate_raw_local_path(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() {
        return Err("empty path");
    }
    if raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err("path contains control characters");
    }
    let bytes = raw.as_bytes();
    // Reject UNC / Win32 device / NT namespace / root-relative paths immediately.
    if bytes[0] == b'\\' || bytes[0] == b'/' {
        return Err("UNC, device, and root-relative paths are forbidden");
    }
    // Require explicit local drive-letter root (`X:\...` or `X:/...`).
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return Err("path must be an absolute local drive path (e.g. C:\\...)");
    }
    // Reject alternate data stream syntax (`C:\foo.txt:stream`) beyond the drive colon at index 1.
    if raw[2..].contains(':') {
        return Err("colons are not permitted outside drive specifier");
    }
    let norm = raw.replace('/', "\\");
    // Reject `..` traversal components pre-FS so canonicalize cannot be used as an existence oracle.
    if norm.split('\\').any(|seg| seg == "..")
        || Path::new(&norm)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err("parent directory '..' segments are forbidden");
    }
    Ok(norm)
}

/// Strips `\\?\` verbatim prefix from a canonicalized Windows path, rejecting `\\?\UNC\` or device paths.
pub fn strip_verbatim_local_prefix(s: &str) -> Option<String> {
    if s.len() >= 8 && s[..8].eq_ignore_ascii_case(r"\\?\UNC\") {
        return None;
    }
    let cleaned = if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest
    } else if s.starts_with(r"\\") || s.starts_with("//") {
        return None;
    } else {
        s
    };
    let b = cleaned.as_bytes();
    if b.len() >= 2
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b.len() == 2 || b[2] == b'\\')
    {
        return Some(cleaned.to_string());
    }
    None
}

/// Checks whether `candidate` (a cleaned local path like `C:\a\b`) lies within `root`
/// (`C:` or `C:\` or `D:\Shared`) respecting strict Windows path-component boundaries.
pub fn path_is_within_root(candidate: &str, root: &str) -> bool {
    let cand = candidate.replace('/', "\\");
    let root_norm = root.replace('/', "\\");
    let root_trim = root_norm.trim_end_matches('\\');
    if root_trim.is_empty() {
        return false;
    }
    let cand_lower = cand.to_lowercase();
    let root_lower = root_trim.to_lowercase();
    if cand_lower == root_lower {
        return true;
    }
    if let Some(rest) = cand_lower.strip_prefix(&root_lower) {
        return rest.starts_with('\\');
    }
    false
}

/// Checks whether a normalized local path is excluded by `ExclusionRules`,
/// normalizing `/` -> `\`, ignoring empty fragments, and checking path boundaries.
pub fn is_path_excluded(full_path: &str, rules: &ExclusionRules) -> bool {
    if rules.excluded_path_fragments.is_empty() {
        return false;
    }
    let norm_path = full_path.replace('/', "\\").to_lowercase();
    for raw_frag in &rules.excluded_path_fragments {
        let frag = raw_frag.trim().replace('/', "\\").to_lowercase();
        if frag.is_empty() {
            continue;
        }
        let trimmed = frag.trim_end_matches('\\');
        if trimmed.is_empty() {
            continue;
        }
        // If fragment is an absolute path prefix (e.g. `C:\Secrets` or `C:\Secrets\`), enforce path boundary.
        let b = trimmed.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            if norm_path == trimmed
                || norm_path
                    .strip_prefix(trimmed)
                    .is_some_and(|rest| rest.starts_with('\\'))
            {
                return true;
            }
            continue;
        }
        // Segment/fragment exclusion (e.g. `\node_modules\`, `\.git\`, or `node_modules`).
        let core = trimmed.trim_start_matches('\\');
        if core.is_empty() {
            continue;
        }
        let needle_mid = format!("\\{core}\\");
        let needle_end = format!("\\{core}");
        if norm_path.contains(&needle_mid) || norm_path.ends_with(&needle_end) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAccessError {
    InvalidPath(&'static str),
    Forbidden(&'static str),
    NotFound,
    NotAFile,
}

/// Validates that `raw_path` refers to a real, non-excluded regular file inside an actively indexed
/// local volume (never UNC, never Win32 device, never relative, never EFU-only), opens the file first
/// to eliminate metadata-to-open TOCTOU, and returns `(File, Metadata, canonical_path)`.
pub fn resolve_and_open_indexed_file(
    raw_path: &str,
    engine: &MultiVolumeEngine,
) -> Result<(File, std::fs::Metadata, PathBuf), FileAccessError> {
    let pre_norm = validate_raw_local_path(raw_path).map_err(FileAccessError::InvalidPath)?;

    // Collect live indexed local volume roots (exclude offline `efu:` lists).
    let live_roots: Vec<String> = engine
        .statuses()
        .into_iter()
        .filter(|v| !v.volume_guid.starts_with("efu:"))
        .map(|v| v.mount_point)
        .collect();

    if live_roots.is_empty() {
        return Err(FileAccessError::Forbidden("no indexed volumes available"));
    }

    // Pre-check containment BEFORE touching the filesystem so unindexed/mapped network drives
    // are never probed by LocalSystem. Allow 8.3 short-name paths (containing `~`, such as
    // `C:\Users\RUNNER~1\...`) on an indexed drive to proceed to canonicalize, mapping any
    // non-existence outside known roots to Forbidden to avoid an existence oracle.
    let mut pre_drive_match = false;
    let mut pre_within_root = false;
    for r in &live_roots {
        let r_bytes = r.as_bytes();
        let p_bytes = pre_norm.as_bytes();
        if r_bytes.len() >= 2
            && p_bytes.len() >= 2
            && r_bytes[0].eq_ignore_ascii_case(&p_bytes[0])
            && r_bytes[1] == b':'
        {
            pre_drive_match = true;
            if path_is_within_root(&pre_norm, r) {
                pre_within_root = true;
                break;
            }
        }
    }
    let may_be_short_alias = pre_norm.contains('~');
    if !pre_drive_match || (!pre_within_root && !may_be_short_alias) {
        return Err(FileAccessError::Forbidden(
            "path is outside indexed volumes",
        ));
    }

    // Canonicalize to resolve symlinks, junctions, `..`, and 8.3 short names.
    let canonical = std::fs::canonicalize(Path::new(&pre_norm)).map_err(|e| {
        if !pre_within_root {
            return FileAccessError::Forbidden("path is outside indexed volumes");
        }
        match e.kind() {
            io::ErrorKind::NotFound => FileAccessError::NotFound,
            io::ErrorKind::PermissionDenied => FileAccessError::Forbidden("permission denied"),
            _ => FileAccessError::NotFound,
        }
    })?;

    let canon_lossy = canonical.to_string_lossy();
    let canon_clean = strip_verbatim_local_prefix(&canon_lossy)
        .ok_or(FileAccessError::Forbidden("canonical target is non-local"))?;

    // Canonicalize indexed folder roots too when comparing, so junctions/case match cleanly.
    let within_indexed_volume = live_roots.iter().any(|root| {
        if path_is_within_root(&canon_clean, root) {
            return true;
        }
        let root_path = if root.len() == 2 && root.ends_with(':') {
            format!("{root}\\")
        } else {
            root.clone()
        };
        if let Ok(canon_root) = std::fs::canonicalize(&root_path)
            && let Some(clean_root) = strip_verbatim_local_prefix(&canon_root.to_string_lossy())
        {
            return path_is_within_root(&canon_clean, &clean_root);
        }
        false
    });
    if !within_indexed_volume {
        return Err(FileAccessError::Forbidden(
            "canonical path escapes indexed volumes",
        ));
    }

    // Enforce ExclusionRules on the canonicalized real path (and pre-normalized path).
    let exclusions = engine.exclusions();
    if engine.is_excluded(&canon_clean)
        || engine.is_excluded(&pre_norm)
        || is_path_excluded(&canon_clean, &exclusions)
        || is_path_excluded(&pre_norm, &exclusions)
    {
        return Err(FileAccessError::Forbidden("path is excluded by policy"));
    }

    // Open-first to eliminate metadata -> open TOCTOU race.
    let file = File::open(&canonical).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => FileAccessError::NotFound,
        io::ErrorKind::PermissionDenied => FileAccessError::Forbidden("cannot open file"),
        _ => FileAccessError::Forbidden("cannot open file"),
    })?;
    let meta = file
        .metadata()
        .map_err(|_| FileAccessError::Forbidden("cannot read file metadata"))?;
    if !meta.is_file() {
        return Err(FileAccessError::NotAFile);
    }

    Ok((file, meta, PathBuf::from(canon_clean)))
}

/// Builds a hardened `Content-Disposition` header value with both a sanitized ASCII fallback
/// `filename="..."` and an RFC 5987 UTF-8 `filename*=UTF-8''...` parameter.
pub fn format_content_disposition(path: &Path) -> String {
    let raw_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("download.bin");

    let mut ascii_fallback = String::with_capacity(raw_name.len());
    for ch in raw_name.chars() {
        let safe = ch.is_ascii()
            && (0x20..=0x7E).contains(&(ch as u32))
            && !matches!(ch, '"' | '\\' | ';' | '/' | '%');
        if safe {
            ascii_fallback.push(ch);
        } else {
            ascii_fallback.push('_');
        }
    }
    let ascii_fallback = ascii_fallback.trim();
    let ascii_final = if ascii_fallback.is_empty() || ascii_fallback.chars().all(|c| c == '_') {
        "download.bin"
    } else {
        ascii_fallback
    };

    let encoded_utf8 = percent_encode_rfc5987(raw_name);
    format!("attachment; filename=\"{ascii_final}\"; filename*=UTF-8''{encoded_utf8}")
}

fn percent_encode_rfc5987(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() * 2);
    for &b in s.as_bytes() {
        // RFC 5987 attr-char: ALPHA / DIGIT / "!" / "#" / "$" / "&" / "+" / "-" / "." / "^" / "_" / "`" / "|" / "~"
        let is_attr_char = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'&'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            );
        if is_attr_char {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Atomically writes `content` to `path` using a unique sibling temporary file and atomic replace.
pub fn atomic_write_file(path: &Path, content: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "state".into());
    tmp_name.push(format!(".{}.{}.tmp", std::process::id(), seq));
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp_path)?;
        f.write_all(content)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = atomic_replace(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

#[cfg(windows)]
fn atomic_replace(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };
    use windows::core::PCWSTR;

    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: Atomically replaces `dst` with fully flushed `src` on the same volume.
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| io::Error::other(e.to_string()))
}

#[cfg(not(windows))]
fn atomic_replace(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::rename(src, dst)
}

/// Atomically writes `content` to `path` with a protected LocalSystem/Administrators-only DACL
/// (`D:P(A;;FA;;;SY)(A;;FA;;;BA)`) applied AT CREATION TIME via `CreateFileW` + `SECURITY_ATTRIBUTES`.
/// Uses the same creation handle (`FILE_GENERIC_WRITE | DELETE`) to atomically rename into `path`
/// (or mark for deletion on error via `FileDispositionInfo`), eliminating any plaintext exposure window.
#[cfg(windows)]
pub fn atomic_write_protected_file(path: &Path, content: &[u8]) -> io::Result<()> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_DISPOSITION_INFO,
        FILE_GENERIC_WRITE, FILE_RENAME_INFO, FILE_SHARE_NONE, FileDispositionInfo, FileRenameInfo,
        FlushFileBuffers, SetFileInformationByHandle, WriteFile,
    };
    use windows::core::PCWSTR;

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: Exclusively owned Win32 file handle.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "auth".into());
    tmp_name.push(format!(".{}.{}.tmp", std::process::id(), seq));
    let tmp_path = path.with_file_name(tmp_name);

    let sddl: Vec<u16> = "D:P(A;;FA;;;SY)(A;;FA;;;BA)"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Parses static protected SDDL into a LocalAlloc security descriptor (fail-closed).
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| io::Error::other(format!("SDDL parse failed: {e}")))?;

    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let tmp_w: Vec<u16> = tmp_path.as_os_str().encode_wide().chain(Some(0)).collect();

    // SAFETY: Creates the new temp file with the protected SY/BA-only DACL atomically at creation time,
    // requesting `DELETE` on the creation handle so we can atomically rename or delete via the same handle.
    let create_res = unsafe {
        CreateFileW(
            PCWSTR(tmp_w.as_ptr()),
            FILE_GENERIC_WRITE.0 | DELETE.0,
            FILE_SHARE_NONE,
            Some(&sa),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    let create_err = create_res.as_ref().err().map(|e| io::Error::other(e.to_string()));

    if !sd.0.is_null() {
        // SAFETY: Frees security descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
        let _ = unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    }

    let handle = match create_res {
        Ok(h) => HandleGuard(h),
        Err(_) => {
            return Err(create_err.unwrap_or_else(|| io::Error::other("CreateFileW failed")));
        }
    };

    let mark_delete_on_close = |h: HANDLE| {
        let disp = FILE_DISPOSITION_INFO { DeleteFile: 1 };
        // SAFETY: Marks `h` (opened with DELETE) for deletion on close if write or rename fails.
        let _ = unsafe {
            SetFileInformationByHandle(
                h,
                FileDispositionInfo,
                (&disp as *const FILE_DISPOSITION_INFO).cast::<c_void>(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        };
    };

    // Write full payload and flush to disk before replacing target.
    let mut rem = content;
    while !rem.is_empty() {
        let mut written = 0u32;
        // SAFETY: Writes readable slice into our open file handle.
        if let Err(e) = unsafe { WriteFile(handle.0, Some(rem), Some(&mut written), None) } {
            mark_delete_on_close(handle.0);
            return Err(io::Error::other(e.to_string()));
        }
        if written == 0 {
            mark_delete_on_close(handle.0);
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        rem = &rem[written as usize..];
    }
    // SAFETY: Flushes file data to storage prior to atomic rename.
    if let Err(e) = unsafe { FlushFileBuffers(handle.0) } {
        mark_delete_on_close(handle.0);
        return Err(io::Error::other(e.to_string()));
    }

    // Atomically rename temp file over `path` using the existing handle (preserves protected DACL).
    let dst_u16: Vec<u16> = path.as_os_str().encode_wide().collect();
    let name_bytes = dst_u16.len() * size_of::<u16>();
    let header_off = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let total_bytes = header_off + name_bytes + size_of::<u16>();
    let words = total_bytes.div_ceil(size_of::<usize>());
    let mut rename_buf = vec![0usize; words];
    // SAFETY: `rename_buf` is usize-aligned and sized to hold `FILE_RENAME_INFO` + UTF-16 destination path + NUL.
    unsafe {
        let info = rename_buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*info).Anonymous.ReplaceIfExists = 1;
        (*info).RootDirectory = HANDLE::default();
        (*info).FileNameLength = name_bytes as u32;
        let dst_ptr = (rename_buf.as_mut_ptr().cast::<u8>()).add(header_off).cast::<u16>();
        std::ptr::copy_nonoverlapping(dst_u16.as_ptr(), dst_ptr, dst_u16.len());
        *dst_ptr.add(dst_u16.len()) = 0;

        if let Err(e) = SetFileInformationByHandle(
            handle.0,
            FileRenameInfo,
            rename_buf.as_ptr().cast::<c_void>(),
            total_bytes as u32,
        ) {
            mark_delete_on_close(handle.0);
            return Err(io::Error::other(e.to_string()));
        }
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn atomic_write_protected_file(path: &Path, content: &[u8]) -> io::Result<()> {
    atomic_write_file(path, content)
}

/// Strips `\r`, `\n`, and `\0` to prevent CRLF protocol/header injection.
pub fn sanitize_single_line(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\r' | '\n' | '\0' => ' ',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_constant_time_eq_and_verify() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"sec"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
        assert!(verify_credentials("admin", "p@ss", "admin", "p@ss"));
        assert!(!verify_credentials("admin", "wrong", "admin", "p@ss"));
        assert!(!verify_credentials("wrong", "p@ss", "admin", "p@ss"));
    }

    #[test]
    fn test_read_bounded_line_caps_memory_and_handles_non_utf8() {
        let mut cur = Cursor::new(b"GET / HTTP/1.1\r\nX-Raw: \xff\xfe\r\n\r\n".to_vec());
        assert_eq!(
            read_bounded_line(&mut cur, 64).unwrap(),
            BoundedLine::Line(b"GET / HTTP/1.1\r\n".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut cur, 64).unwrap(),
            BoundedLine::Line(b"X-Raw: \xff\xfe\r\n".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut cur, 64).unwrap(),
            BoundedLine::Line(b"\r\n".to_vec())
        );
        assert_eq!(read_bounded_line(&mut cur, 64).unwrap(), BoundedLine::Eof);

        // Endless line without LF must return TooLong without allocating more than max_bytes + 1.
        let mut huge = Cursor::new(vec![b'A'; 4096]);
        assert_eq!(read_bounded_line(&mut huge, 128).unwrap(), BoundedLine::TooLong);
    }

    #[test]
    fn test_validate_raw_local_path_rejects_unc_device_and_relative() {
        assert!(validate_raw_local_path(r"\\attacker\share\file.txt").is_err());
        assert!(validate_raw_local_path(r"//attacker/share/file.txt").is_err());
        assert!(validate_raw_local_path(r"\\.\PhysicalDrive0").is_err());
        assert!(validate_raw_local_path(r"\\?\C:\Windows\win.ini").is_err());
        assert!(validate_raw_local_path(r"\??\C:\Windows\win.ini").is_err());
        assert!(validate_raw_local_path(r"relative\file.txt").is_err());
        assert!(validate_raw_local_path(r"C:drive_relative.txt").is_err());
        assert!(validate_raw_local_path(r"\root_relative.txt").is_err());
        assert!(validate_raw_local_path("C:\\a\\b\r\n").is_err());
        assert!(validate_raw_local_path(r"C:\test.txt:ads").is_err());
        assert!(validate_raw_local_path(r"C:\allowed\..\outside\secret.txt").is_err());
        assert!(validate_raw_local_path("C:/allowed/../outside/secret.txt").is_err());

        assert_eq!(
            validate_raw_local_path(r"C:\Users\Alice\doc.txt").unwrap(),
            r"C:\Users\Alice\doc.txt"
        );
        assert_eq!(
            validate_raw_local_path("D:/Work/a.rs").unwrap(),
            r"D:\Work\a.rs"
        );
    }

    #[test]
    fn test_path_boundary_and_exclusion_matching() {
        assert!(path_is_within_root(r"C:\Windows\win.ini", "C:"));
        assert!(path_is_within_root(r"D:\Shared\doc.txt", r"D:\Shared"));
        assert!(!path_is_within_root(r"D:\SharedSecret\doc.txt", r"D:\Shared"));
        assert!(!path_is_within_root(r"E:\doc.txt", "C:"));

        let rules = ExclusionRules {
            excluded_path_fragments: vec![
                "".into(),
                r"\secret\".into(),
                r"C:\Private".into(),
            ],
        };
        assert!(is_path_excluded(r"C:\work\secret\keys.txt", &rules));
        assert!(is_path_excluded(r"C:\Private\a.txt", &rules));
        assert!(!is_path_excluded(r"C:\PrivateOther\a.txt", &rules));
        assert!(!is_path_excluded(r"C:\work\public\readme.md", &rules));
    }

    #[test]
    fn test_unix_secs_to_mdtm_utc_preserves_seconds() {
        // 2026-12-17 10:30:45 UTC
        let secs = 1_797_503_445i64;
        assert_eq!(unix_secs_to_mdtm_utc(secs), "20261217103045");
        assert_eq!(unix_secs_to_mdtm_utc(0), "19700101000000");
    }

    #[test]
    fn test_content_disposition_sanitization_and_rfc5987() {
        let cd = format_content_disposition(Path::new(r#"C:\dir\a;b"c\d.txt"#));
        assert!(!cd.contains('\r') && !cd.contains('\n'));
        assert!(cd.contains("filename*=UTF-8''"));

        let cd_utf8 = format_content_disposition(Path::new(r"C:\dir\项目规划.md"));
        assert!(cd_utf8.starts_with("attachment; filename=\""));
        assert!(cd_utf8.contains("filename*=UTF-8''%E9%A1%B9%E7%9B%AE%E8%A7%84%E5%88%92.md"));
    }
}
