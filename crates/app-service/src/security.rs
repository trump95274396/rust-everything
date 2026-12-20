use index_engine::MultiVolumeEngine;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
#[cfg(not(windows))]
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Dependency-free FIPS 180-4 SHA-256 digest used for fixed-length constant-time secret comparison.
fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let compress = |h: &mut [u32; 8], block: &[u8]| {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let off = i * 4;
            *slot =
                u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    };

    let (chunks, rem) = data.as_chunks::<64>();
    for blk in chunks {
        compress(&mut h, blk);
    }
    let mut tail = [0u8; 128];
    tail[..rem.len()].copy_from_slice(rem);
    tail[rem.len()] = 0x80;
    let total_bits = (data.len() as u64).wrapping_mul(8);
    let pad_len = if rem.len() < 56 { 64 } else { 128 };
    tail[pad_len - 8..pad_len].copy_from_slice(&total_bits.to_be_bytes());
    compress(&mut h, &tail[..64]);
    if pad_len == 128 {
        compress(&mut h, &tail[64..128]);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Constant-time secret comparison over fixed 32-byte SHA-256 digests so neither byte content
/// nor expected secret length creates an early-exit or length-threshold timing oracle.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let da = sha256_digest(a);
    let db = sha256_digest(b);
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= da[i] ^ db[i];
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

type WorkerJob = Box<dyn FnOnce() + Send + 'static>;

struct PoolState {
    queue: VecDeque<WorkerJob>,
    spawned: usize,
    active: usize,
    closed: bool,
}

/// Bounded reusable worker thread pool with immediate non-blocking admission control.
#[derive(Clone)]
pub struct WorkerPool {
    inner: Arc<(Mutex<PoolState>, Condvar)>,
    max_workers: usize,
    name_prefix: &'static str,
}

impl WorkerPool {
    pub fn new(name_prefix: &'static str, max_workers: usize) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(PoolState {
                    queue: VecDeque::new(),
                    spawned: 0,
                    active: 0,
                    closed: false,
                }),
                Condvar::new(),
            )),
            max_workers: max_workers.max(1),
            name_prefix,
        }
    }

    /// Submits `job(arg)` if `active + queued < max_workers`; otherwise returns `Err(arg)` immediately
    /// so callers can respond with `503` / `421` on the rejected socket without cloning handles.
    pub fn try_execute_with<T: Send + 'static, F: FnOnce(T) + Send + 'static>(
        &self,
        arg: T,
        job: F,
    ) -> Result<(), T> {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed || st.active + st.queue.len() >= self.max_workers {
            return Err(arg);
        }
        st.queue.push_back(Box::new(move || job(arg)));
        let should_spawn =
            st.spawned < self.max_workers && (st.active + st.queue.len() > st.spawned);
        if should_spawn {
            st.spawned += 1;
        }
        drop(st);

        if should_spawn {
            let shared = Arc::clone(&self.inner);
            let name = self.name_prefix;
            if std::thread::Builder::new()
                .name(name.into())
                .spawn(move || worker_loop(shared))
                .is_err()
            {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                st.spawned = st.spawned.saturating_sub(1);
                tracing::warn!(pool = name, "failed to spawn reusable worker thread");
            }
        }
        cv.notify_one();
        Ok(())
    }

    /// Signals idle workers to exit without blocking on in-flight socket reads.
    pub fn shutdown(&self) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        st.queue.clear();
        cv.notify_all();
    }
}

fn worker_loop(shared: Arc<(Mutex<PoolState>, Condvar)>) {
    let (lock, cv) = &*shared;
    const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
    loop {
        let job = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = st.queue.pop_front() {
                    st.active += 1;
                    break Some(j);
                }
                if st.closed {
                    st.spawned = st.spawned.saturating_sub(1);
                    break None;
                }
                let (next_st, timeout) = cv
                    .wait_timeout(st, IDLE_TIMEOUT)
                    .unwrap_or_else(|e| e.into_inner());
                st = next_st;
                if timeout.timed_out() && st.queue.is_empty() {
                    st.spawned = st.spawned.saturating_sub(1);
                    break None;
                }
            }
        };
        let Some(job) = job else {
            return;
        };
        job();
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.active = st.active.saturating_sub(1);
    }
}

#[cfg(windows)]
mod wsa_poll {
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::io::AsRawSocket;

    const POLLIN: i16 = 0x0300; // POLLRDNORM (0x0100) | POLLRDBAND (0x0200)

    #[repr(C)]
    struct WsaPollFd {
        fd: usize,
        events: i16,
        revents: i16,
    }

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fdarray: *mut WsaPollFd, fds: u32, timeout: i32) -> i32;
    }

    fn poll_raw_socket(raw: usize, timeout_ms: i32) -> bool {
        let mut pfd = WsaPollFd {
            fd: raw,
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to a single valid socket descriptor for the duration of `WSAPoll`.
        let rc = unsafe { WSAPoll(&mut pfd, 1, timeout_ms) };
        rc > 0 && pfd.revents != 0
    }

    pub fn poll_listener_readable(listener: &TcpListener, timeout_ms: i32) -> bool {
        poll_raw_socket(listener.as_raw_socket() as usize, timeout_ms)
    }

    pub fn poll_stream_readable(stream: &TcpStream, timeout_ms: i32) -> bool {
        poll_raw_socket(stream.as_raw_socket() as usize, timeout_ms)
    }
}

#[cfg(windows)]
pub use wsa_poll::{poll_listener_readable, poll_stream_readable};

#[cfg(not(windows))]
pub fn poll_listener_readable(_listener: &TcpListener, timeout_ms: i32) -> bool {
    std::thread::sleep(Duration::from_millis(timeout_ms.clamp(1, 50) as u64));
    true
}

#[cfg(not(windows))]
pub fn poll_stream_readable(_stream: &TcpStream, timeout_ms: i32) -> bool {
    std::thread::sleep(Duration::from_millis(timeout_ms.clamp(1, 50) as u64));
    true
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
    // Reject reserved Win32 DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`).
    for seg in norm.split('\\').skip(1) {
        if seg.is_empty() {
            continue;
        }
        let stem = seg
            .split('.')
            .next()
            .unwrap_or(seg)
            .trim_end_matches([' ', '.']);
        if is_reserved_dos_device_name(stem) {
            return Err("reserved Windows device name is forbidden");
        }
    }
    Ok(norm)
}

#[inline]
fn is_reserved_dos_device_name(stem: &str) -> bool {
    let bytes = stem.as_bytes();
    if bytes.len() == 3 {
        return stem.eq_ignore_ascii_case("CON")
            || stem.eq_ignore_ascii_case("PRN")
            || stem.eq_ignore_ascii_case("AUX")
            || stem.eq_ignore_ascii_case("NUL");
    }
    if bytes.len() == 4 {
        let prefix = &stem[..3];
        let digit = bytes[3];
        return (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
            && (b'1'..=b'9').contains(&digit);
    }
    false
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
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'\\')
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
#[cfg(test)]
pub fn is_path_excluded(full_path: &str, rules: &index_engine::ExclusionRules) -> bool {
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

    // Reuse cached live local NTFS/folder volume roots (excludes offline `efu:` lists).
    let live_roots = engine.cached_live_local_roots();

    if live_roots.is_empty() {
        return Err(FileAccessError::Forbidden("no indexed volumes available"));
    }

    // Pre-check containment BEFORE touching the filesystem so unindexed/mapped network drives
    // are never probed by LocalSystem. Allow 8.3 short-name paths (containing `~`, such as
    // `C:\Users\RUNNER~1\...`) on an indexed drive to proceed to canonicalize, mapping any
    // non-existence outside known roots to Forbidden to avoid an existence oracle.
    let mut pre_drive_match = false;
    let mut pre_within_root = false;
    for r in live_roots.iter() {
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
    if engine.is_excluded(&canon_clean) || engine.is_excluded(&pre_norm) {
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
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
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
    let create_err = create_res
        .as_ref()
        .err()
        .map(|e| io::Error::other(e.to_string()));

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
        let dst_ptr = (rename_buf.as_mut_ptr().cast::<u8>())
            .add(header_off)
            .cast::<u16>();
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

/// Writes `s` to `w`, replacing `\r`, `\n`, and `\0` with spaces without allocating.
pub fn write_sanitized_single_line<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\r' || b == b'\n' || b == 0 {
            if idx > start {
                w.write_all(&bytes[start..idx])?;
            }
            w.write_all(b" ")?;
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    Ok(())
}

/// Strips `\r`, `\n`, and `\0` to prevent CRLF protocol/header injection.
pub fn sanitize_single_line(s: &str) -> String {
    if !s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\r' | '\n' | '\0' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_constant_time_eq_and_verify() {
        let to_hex = |d: [u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(
            to_hex(sha256_digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(sha256_digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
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
        assert_eq!(
            read_bounded_line(&mut huge, 128).unwrap(),
            BoundedLine::TooLong
        );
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
        assert!(validate_raw_local_path(r"C:\dir\CON").is_err());
        assert!(validate_raw_local_path(r"C:\dir\nul.txt").is_err());
        assert!(validate_raw_local_path(r"C:\COM1.log").is_err());
        assert!(validate_raw_local_path(r"C:\dir\LPT9 .txt").is_err());

        assert_eq!(
            validate_raw_local_path(r"C:\dir\console.txt").unwrap(),
            r"C:\dir\console.txt"
        );
        assert_eq!(
            validate_raw_local_path(r"C:\dir\compile.rs").unwrap(),
            r"C:\dir\compile.rs"
        );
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
        assert!(!path_is_within_root(
            r"D:\SharedSecret\doc.txt",
            r"D:\Shared"
        ));
        assert!(!path_is_within_root(r"E:\doc.txt", "C:"));

        let rules = index_engine::ExclusionRules {
            excluded_path_fragments: vec!["".into(), r"\secret\".into(), r"C:\Private".into()],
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
