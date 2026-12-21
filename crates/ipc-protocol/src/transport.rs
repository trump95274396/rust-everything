use thiserror::Error;

/// Default Windows Named Pipe path connecting `everything-svc` (LocalSystem) and non-elevated GUI/CLI clients.
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\rust-everything-svc-v1";

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC service is not running or unreachable on {0}")]
    ServiceUnavailable(String),

    #[error("IPC protocol error: {0}")]
    Protocol(&'static str),

    #[error("IPC frame exceeds maximum size")]
    FrameTooLarge,

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, IpcError>;

#[cfg(windows)]
mod win_pipe {
    use super::*;
    use crate::wire::{
        IpcRequest, IpcResponse, MAX_FRAME_BYTES, MAX_REQUEST_FRAME_BYTES, decode_request,
        decode_response, encode_request_framed, encode_response_framed,
    };
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING,
        ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, DuplicateToken, DuplicateTokenEx, EqualSid,
        GetTokenInformation, ImpersonateLoggedOnUser, PSECURITY_DESCRIPTOR, PSID, RevertToSelf,
        SECURITY_ATTRIBUTES, SECURITY_IMPERSONATION_LEVEL, SecurityDelegation,
        SecurityIdentification, SecurityImpersonation, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
        TOKEN_QUERY, TOKEN_USER, TokenImpersonation, TokenImpersonationLevel, TokenUser,
        WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid, WinInteractiveSid, WinLocalSystemSid,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT, WriteFile,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetCurrentThread, INFINITE, OpenProcess, OpenProcessToken,
        OpenThreadToken, PROCESS_QUERY_LIMITED_INFORMATION, ResetEvent, SetEvent,
        WaitForMultipleObjects, WaitForSingleObject,
    };
    use windows::core::{BOOL, PCWSTR};

    /// Hardened Named Pipe DACL SDDL:
    /// - `SY` (LocalSystem) & `BA` (Administrators): Full control (`GA`)
    /// - `AU` (Authenticated Users): `0x0012019b` = `FILE_GENERIC_READ | FILE_WRITE_DATA | FILE_WRITE_EA | FILE_WRITE_ATTRIBUTES`
    ///   (explicitly EXCLUDES `FILE_CREATE_PIPE_INSTANCE = 0x0004`, blocking unprivileged pipe squatting/MITM).
    pub const PIPE_DACL_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;AU)";

    /// Chunk size used when reading incoming frames so a 4-byte length prefix cannot trigger eager multi-MiB allocation.
    const READ_CHUNK_BYTES: usize = 256 * 1024;
    /// Maximum single overlapped write chunk size (4 MiB).
    const WRITE_CHUNK_BYTES: usize = 4 * 1024 * 1024;
    /// Kernel Named Pipe inbound/outbound buffer size (256 KiB).
    const PIPE_BUFFER_BYTES: u32 = 256 * 1024;
    /// Server-side idle read timeout waiting for the start of a request frame.
    const SERVER_IDLE_READ_TIMEOUT_MS: u32 = 30_000;
    /// Server-side timeout while reading the remainder of an in-progress frame.
    const SERVER_FRAME_BODY_TIMEOUT_MS: u32 = 15_000;
    /// Server-side timeout writing a response frame to a client.
    const SERVER_WRITE_TIMEOUT_MS: u32 = 15_000;
    /// Client-side timeout writing a request frame.
    const CLIENT_WRITE_TIMEOUT_MS: u32 = 15_000;
    /// Client-side timeout waiting for a response (allows slow `RescanAll` / `AddFolder` operations).
    const CLIENT_READ_TIMEOUT_MS: u32 = 120_000;

    struct OwnedHandle(HANDLE);
    // SAFETY: Win32 handles wrapped here are uniquely owned and closed on drop.
    unsafe impl Send for OwnedHandle {}
    // SAFETY: Event handles used for signalling are thread-safe Win32 kernel objects.
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: Exclusively owned Win32 kernel handle.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct RevertGuard;
    impl Drop for RevertGuard {
        fn drop(&mut self) {
            // SAFETY: Always restores process security context after thread impersonation.
            let _ = unsafe { RevertToSelf() };
        }
    }

    /// Duplicated `SecurityImpersonation` token that can be safely passed into Rayon worker threads
    /// to impersonate a Named Pipe client during Stage 2 `content:` file scanning.
    #[derive(Clone)]
    pub struct ClientImpersonationToken(Arc<OwnedHandle>);

    /// Thread-bound RAII guard (`!Send`) reverting OS thread impersonation on drop.
    pub struct ThreadImpersonationGuard(std::marker::PhantomData<*mut ()>);

    impl Drop for ThreadImpersonationGuard {
        fn drop(&mut self) {
            // SAFETY: Guard is `!Send`, guaranteeing `RevertToSelf()` executes on the exact thread
            // that entered `ImpersonateLoggedOnUser`.
            let _ = unsafe { RevertToSelf() };
        }
    }

    impl ClientImpersonationToken {
        /// Impersonates the captured client token on the current OS thread until the guard drops.
        pub fn enter_current_thread(&self) -> std::io::Result<ThreadImpersonationGuard> {
            // SAFETY: `self.0` holds an owned `SecurityImpersonation` token handle.
            unsafe { ImpersonateLoggedOnUser(self.0.0) }.map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("ImpersonateLoggedOnUser failed: {e}"),
                )
            })?;
            Ok(ThreadImpersonationGuard(std::marker::PhantomData))
        }
    }

    /// Handler return type allowing either typed `IpcResponse` or pre-framed raw bytes (zero-copy V2).
    pub enum RawOrTypedResponse {
        Typed(IpcResponse),
        Framed(Vec<u8>),
    }

    impl From<IpcResponse> for RawOrTypedResponse {
        fn from(r: IpcResponse) -> Self {
            Self::Typed(r)
        }
    }

    /// Security context of a connected Named Pipe client (queried after the first `ReadFile`).
    /// Intentionally does NOT implement `Clone` or `Copy` so its borrowed `pipe_handle` cannot
    /// escape the lifetime of `serve_loop_with_client_ctx`.
    #[derive(Debug)]
    pub struct PipeClientContext {
        /// Client holds an elevated Administrators or LocalSystem token.
        pub is_elevated: bool,
        /// Client runs under the exact same user SID as this server process.
        pub is_same_user: bool,
        /// Client belongs to a local interactive desktop session (`WinInteractiveSid`).
        pub is_interactive: bool,
        /// Whether this server process itself runs elevated (Admin/LocalSystem).
        /// Used to prevent UAC split-token bypass when an elevated `console` server serves
        /// a non-elevated Medium-IL client sharing the same `TokenUser` SID.
        pub server_is_elevated: bool,
        can_pipe_impersonate: bool,
        pipe_handle: HANDLE,
    }

    impl PipeClientContext {
        /// Constructs a synthetic context without a live pipe handle (useful for unit tests).
        pub fn synthetic(is_elevated: bool, is_same_user: bool, is_interactive: bool) -> Self {
            Self {
                is_elevated,
                is_same_user,
                is_interactive,
                server_is_elevated: false,
                can_pipe_impersonate: false,
                pipe_handle: INVALID_HANDLE_VALUE,
            }
        }

        /// Sets `server_is_elevated` on a synthetic context (for testing UAC split-token behavior).
        pub fn with_server_elevated(mut self, server_is_elevated: bool) -> Self {
            self.server_is_elevated = server_is_elevated;
            self
        }

        /// Returns true if the client is an elevated admin/SYSTEM, the server's own user SID,
        /// or a local interactive desktop user.
        pub fn is_authorized_local_user(&self) -> bool {
            self.is_elevated || self.is_same_user || self.is_interactive
        }

        /// Executes `f` under the client's filesystem security context:
        /// - If the client is already elevated (`BA`/`SY`), or shares the server's user SID while
        ///   the server itself is NOT elevated (non-elevated `console` mode), runs directly.
        /// - Otherwise (including `LocalSystem` service OR elevated `console` server serving a
        ///   Medium-IL UAC split-token process of the same user), impersonates the client at
        ///   `SecurityImpersonation` level for the duration of `f` so OS NTFS ACLs enforce the
        ///   client's own read permissions, failing closed if impersonation cannot be established.
        pub fn run_as_client<T, F: FnOnce() -> T>(&self, f: F) -> std::io::Result<T> {
            if self.is_elevated || (self.is_same_user && !self.server_is_elevated) {
                return Ok(f());
            }
            if self.pipe_handle.is_invalid() || self.pipe_handle == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "cannot verify client filesystem permissions without active pipe",
                ));
            }

            // Path 1: Only attempt pipe impersonation when initial handshake confirmed it works.
            // SAFETY: `RevertGuard` guarantees `RevertToSelf()` runs before returning.
            if self.can_pipe_impersonate
                && unsafe { ImpersonateNamedPipeClient(self.pipe_handle) }.is_ok()
            {
                let guard = RevertGuard;
                if current_thread_can_impersonate_fs() {
                    return Ok(f());
                }
                drop(guard);
            }

            // Path 2: For local clients opened with `SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS`
            // (local-only since `PIPE_REJECT_REMOTE_CLIENTS` is enforced), duplicate the client's
            // process primary token as a `SecurityImpersonation` token and bind it to this thread.
            let imp_tok = duplicate_client_pid_token(self.pipe_handle, true)?;
            // SAFETY: Impersonates duplicated client token on current thread; `RevertGuard` calls `RevertToSelf()`.
            unsafe { ImpersonateLoggedOnUser(imp_tok.0) }.map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("ImpersonateLoggedOnUser failed: {e}"),
                )
            })?;
            let _guard = RevertGuard;
            Ok(f())
        }

        /// Captures a `Send + Sync` duplicated `SecurityImpersonation` token for worker-thread disk I/O
        /// (returns `Ok(None)` when the client already has equal or higher privilege than the server).
        pub fn capture_impersonation_token(
            &self,
        ) -> std::io::Result<Option<ClientImpersonationToken>> {
            if self.is_elevated || (self.is_same_user && !self.server_is_elevated) {
                return Ok(None);
            }
            if self.pipe_handle.is_invalid() || self.pipe_handle == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "cannot capture client impersonation token without active pipe",
                ));
            }

            if self.can_pipe_impersonate
                && unsafe { ImpersonateNamedPipeClient(self.pipe_handle) }.is_ok()
            {
                let guard = RevertGuard;
                if current_thread_can_impersonate_fs() {
                    let mut thread_tok = HANDLE::default();
                    let open_ok = unsafe {
                        OpenThreadToken(
                            GetCurrentThread(),
                            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_IMPERSONATE,
                            true,
                            &mut thread_tok,
                        )
                    }
                    .is_ok();
                    if open_ok {
                        let tok_guard = OwnedHandle(thread_tok);
                        let mut dup = HANDLE::default();
                        let dup_ok = unsafe {
                            DuplicateTokenEx(
                                tok_guard.0,
                                TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE,
                                None,
                                SecurityImpersonation,
                                TokenImpersonation,
                                &mut dup,
                            )
                        }
                        .is_ok();
                        drop(guard);
                        if dup_ok {
                            return Ok(Some(ClientImpersonationToken(Arc::new(OwnedHandle(dup)))));
                        }
                    } else {
                        drop(guard);
                    }
                } else {
                    drop(guard);
                }
            }

            let imp_tok = duplicate_client_pid_token(self.pipe_handle, true)?;
            Ok(Some(ClientImpersonationToken(Arc::new(imp_tok))))
        }
    }

    /// Thread-safe manual-reset Win32 event used to cancel overlapped `accept_cancellable` and I/O waits.
    #[derive(Clone)]
    pub struct PipeCancelToken {
        cancelled: Arc<AtomicBool>,
        event: Arc<OwnedHandle>,
    }

    impl PipeCancelToken {
        pub fn new() -> Result<Self> {
            // SAFETY: Creates unnamed manual-reset event initialized to non-signaled.
            let ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            Ok(Self {
                cancelled: Arc::new(AtomicBool::new(false)),
                event: Arc::new(OwnedHandle(ev)),
            })
        }

        pub fn cancel(&self) {
            self.cancelled.store(true, Ordering::SeqCst);
            // SAFETY: Signals the owned Win32 manual-reset event to wake waiting threads.
            let _ = unsafe { SetEvent(self.event.0) };
        }

        pub fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::SeqCst)
        }

        fn raw_handle(&self) -> HANDLE {
            self.event.0
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn win_err_code(e: &windows::core::Error) -> u32 {
        let hr = e.code().0 as u32;
        if (hr & 0xFFFF_0000) == 0x8007_0000 {
            hr & 0xFFFF
        } else {
            hr
        }
    }

    fn create_manual_event() -> Result<OwnedHandle> {
        // SAFETY: Creates unnamed manual-reset Win32 event for overlapped I/O.
        let h = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(OwnedHandle(h))
    }

    fn cancel_and_drain_overlapped(handle: HANDLE, overlapped: &OVERLAPPED) {
        // SAFETY: Cancels the pending IRP associated with `overlapped` and waits for kernel release
        // before the caller's stack-allocated `OVERLAPPED` and buffers go out of scope.
        unsafe {
            let _ = CancelIoEx(handle, Some(overlapped));
            let mut ignored = 0u32;
            let _ = GetOverlappedResult(handle, overlapped, &mut ignored, true);
        }
    }

    fn wait_overlapped_io(
        handle: HANDLE,
        io_event: HANDLE,
        overlapped: &OVERLAPPED,
        timeout_ms: u32,
        cancel: Option<&PipeCancelToken>,
    ) -> Result<u32> {
        let wait_res = if let Some(tok) = cancel {
            if tok.is_cancelled() {
                cancel_and_drain_overlapped(handle, overlapped);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "IPC operation cancelled",
                )
                .into());
            }
            let handles = [io_event, tok.raw_handle()];
            // SAFETY: Both event handles remain valid for the duration of the wait.
            unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) }
        } else {
            // SAFETY: `io_event` remains valid for the duration of the wait.
            unsafe { WaitForSingleObject(io_event, timeout_ms) }
        };

        if wait_res == WAIT_OBJECT_0 {
            let mut transferred: u32 = 0;
            // SAFETY: `io_event` is signaled; query completed I/O status without blocking.
            match unsafe { GetOverlappedResult(handle, overlapped, &mut transferred, false) } {
                Ok(()) => Ok(transferred),
                Err(e) if win_err_code(&e) == ERROR_BROKEN_PIPE.0 => Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "broken pipe",
                )
                .into()),
                Err(e) if win_err_code(&e) == ERROR_OPERATION_ABORTED.0 => Err(
                    std::io::Error::new(std::io::ErrorKind::Interrupted, "IPC operation aborted")
                        .into(),
                ),
                Err(e) => Err(std::io::Error::other(e.to_string()).into()),
            }
        } else if wait_res.0 == WAIT_OBJECT_0.0 + 1 {
            cancel_and_drain_overlapped(handle, overlapped);
            Err(
                std::io::Error::new(std::io::ErrorKind::Interrupted, "IPC operation cancelled")
                    .into(),
            )
        } else if wait_res == WAIT_TIMEOUT {
            cancel_and_drain_overlapped(handle, overlapped);
            Err(
                std::io::Error::new(std::io::ErrorKind::TimedOut, "IPC pipe operation timed out")
                    .into(),
            )
        } else {
            // Capture GetLastError() BEFORE CancelIoEx/GetOverlappedResult can clobber it!
            let os_err = std::io::Error::last_os_error();
            cancel_and_drain_overlapped(handle, overlapped);
            Err(os_err.into())
        }
    }

    #[inline]
    fn remaining_timeout_ms(deadline: Instant) -> Result<u32> {
        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "IPC pipe operation timed out",
            )
            .into());
        }
        let rem = deadline.duration_since(now);
        Ok(rem.as_millis().clamp(1, u32::MAX as u128) as u32)
    }

    fn write_all_overlapped(
        handle: HANDLE,
        io_event: HANDLE,
        mut data: &[u8],
        timeout_ms: u32,
        cancel: Option<&PipeCancelToken>,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        while !data.is_empty() {
            let rem_ms = remaining_timeout_ms(deadline)?;
            // SAFETY: Resets manual-reset event before issuing next overlapped write.
            let _ = unsafe { ResetEvent(io_event) };
            let mut overlapped = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            let chunk_len = data.len().min(WRITE_CHUNK_BYTES);
            let mut written: u32 = 0;
            // SAFETY: `data[..chunk_len]` and `overlapped` remain alive until completion or cancellation drain.
            let res = unsafe {
                WriteFile(
                    handle,
                    Some(&data[..chunk_len]),
                    Some(&mut written),
                    Some(&mut overlapped),
                )
            };
            let transferred = match res {
                Ok(()) => {
                    if written > 0 {
                        written
                    } else {
                        wait_overlapped_io(handle, io_event, &overlapped, rem_ms, cancel)?
                    }
                }
                Err(e) if win_err_code(&e) == ERROR_IO_PENDING.0 => {
                    wait_overlapped_io(handle, io_event, &overlapped, rem_ms, cancel)?
                }
                Err(e) if win_err_code(&e) == ERROR_BROKEN_PIPE.0 => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "broken pipe during write",
                    )
                    .into());
                }
                Err(e) => return Err(std::io::Error::other(e.to_string()).into()),
            };
            if transferred == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "pipe closed during write",
                )
                .into());
            }
            data = &data[transferred as usize..];
        }
        Ok(())
    }

    fn read_some_overlapped(
        handle: HANDLE,
        io_event: HANDLE,
        buf: &mut [u8],
        timeout_ms: u32,
        cancel: Option<&PipeCancelToken>,
    ) -> Result<usize> {
        // SAFETY: Resets manual-reset event before issuing next overlapped read.
        let _ = unsafe { ResetEvent(io_event) };
        let mut overlapped = OVERLAPPED {
            hEvent: io_event,
            ..Default::default()
        };
        let mut got: u32 = 0;
        // SAFETY: `buf` and `overlapped` remain alive until completion or cancellation drain.
        let res = unsafe { ReadFile(handle, Some(buf), Some(&mut got), Some(&mut overlapped)) };
        let transferred = match res {
            Ok(()) => {
                if got > 0 {
                    got
                } else {
                    wait_overlapped_io(handle, io_event, &overlapped, timeout_ms, cancel)?
                }
            }
            Err(e) if win_err_code(&e) == ERROR_IO_PENDING.0 => {
                wait_overlapped_io(handle, io_event, &overlapped, timeout_ms, cancel)?
            }
            Err(e) if win_err_code(&e) == ERROR_BROKEN_PIPE.0 => {
                return Err(
                    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "broken pipe").into(),
                );
            }
            Err(e) => return Err(std::io::Error::other(e.to_string()).into()),
        };
        Ok(transferred as usize)
    }

    fn read_exact_overlapped_deadline(
        handle: HANDLE,
        io_event: HANDLE,
        mut buf: &mut [u8],
        deadline: Instant,
        cancel: Option<&PipeCancelToken>,
    ) -> Result<()> {
        while !buf.is_empty() {
            let rem_ms = remaining_timeout_ms(deadline)?;
            let n = read_some_overlapped(handle, io_event, buf, rem_ms, cancel)?;
            if n == 0 {
                return Err(
                    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "pipe EOF").into(),
                );
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }

    /// Drains any unread inbound bytes (e.g. payload following an oversized frame length prefix)
    /// until the client closes the pipe or `max_wait` elapses, preventing `DisconnectNamedPipe`
    /// from discarding an in-flight `IpcResponse::Error` frame before the client reads it.
    fn drain_until_eof_or_deadline(
        handle: HANDLE,
        io_event: HANDLE,
        max_wait: Duration,
        cancel: Option<&PipeCancelToken>,
    ) {
        const MAX_DRAIN_BYTES: usize = 2 * 1024 * 1024;
        let deadline = Instant::now() + max_wait;
        let mut discard = [0u8; 4096];
        let mut total = 0usize;
        while total < MAX_DRAIN_BYTES {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let rem_ms = rem.as_millis().clamp(1, u32::MAX as u128) as u32;
            match read_some_overlapped(handle, io_event, &mut discard, rem_ms, cancel) {
                Ok(0) | Err(_) => break,
                Ok(n) => total += n,
            }
        }
    }

    fn write_framed_overlapped(
        handle: HANDLE,
        io_event: HANDLE,
        framed: &[u8],
        max_bytes: usize,
        timeout_ms: u32,
        cancel: Option<&PipeCancelToken>,
    ) -> Result<()> {
        if framed.len() < 4 || framed.len() - 4 > max_bytes {
            return Err(IpcError::FrameTooLarge);
        }
        write_all_overlapped(handle, io_event, framed, timeout_ms, cancel)
    }

    /// Reads a length-prefixed frame directly into `payload` in bounded 256 KiB steps
    /// under a single whole-frame deadline (prevents eager multi-MiB alloc & slow-drip DoS).
    fn read_frame_overlapped(
        handle: HANDLE,
        io_event: HANDLE,
        max_bytes: usize,
        header_timeout_ms: u32,
        body_timeout_ms: u32,
        cancel: Option<&PipeCancelToken>,
    ) -> Result<Vec<u8>> {
        let mut len_buf = [0u8; 4];
        let hdr_deadline = Instant::now() + Duration::from_millis(header_timeout_ms as u64);
        read_exact_overlapped_deadline(handle, io_event, &mut len_buf, hdr_deadline, cancel)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len > max_bytes {
            return Err(IpcError::FrameTooLarge);
        }
        let body_deadline = Instant::now() + Duration::from_millis(body_timeout_ms as u64);
        let mut payload = Vec::with_capacity(len.min(READ_CHUNK_BYTES));
        let mut remaining = len;
        while remaining > 0 {
            let take = remaining.min(READ_CHUNK_BYTES);
            let start = payload.len();
            payload.resize(start + take, 0);
            read_exact_overlapped_deadline(
                handle,
                io_event,
                &mut payload[start..start + take],
                body_deadline,
                cancel,
            )?;
            remaining -= take;
        }
        Ok(payload)
    }

    fn cached_well_known_sid(sid_type: WELL_KNOWN_SID_TYPE) -> Option<[u8; 68]> {
        fn build(t: WELL_KNOWN_SID_TYPE) -> Option<[u8; 68]> {
            let mut sid_buf = [0u8; 68]; // SECURITY_MAX_SID_SIZE
            let mut sid_size = sid_buf.len() as u32;
            // SAFETY: Writes a well-known SID into our stack buffer.
            unsafe {
                CreateWellKnownSid(
                    t,
                    None,
                    Some(PSID(sid_buf.as_mut_ptr().cast())),
                    &mut sid_size,
                )
            }
            .ok()?;
            Some(sid_buf)
        }

        static SID_BA: OnceLock<Option<[u8; 68]>> = OnceLock::new();
        static SID_SY: OnceLock<Option<[u8; 68]>> = OnceLock::new();
        static SID_IU: OnceLock<Option<[u8; 68]>> = OnceLock::new();

        if sid_type == WinBuiltinAdministratorsSid {
            *SID_BA.get_or_init(|| build(sid_type))
        } else if sid_type == WinLocalSystemSid {
            *SID_SY.get_or_init(|| build(sid_type))
        } else if sid_type == WinInteractiveSid {
            *SID_IU.get_or_init(|| build(sid_type))
        } else {
            build(sid_type)
        }
    }

    fn token_has_well_known_sid(imp_token: HANDLE, sid_type: WELL_KNOWN_SID_TYPE) -> bool {
        let Some(mut sid_buf) = cached_well_known_sid(sid_type) else {
            return false;
        };
        let mut is_member = BOOL(0);
        // SAFETY: Checks enabled SID membership against the provided impersonation token.
        unsafe {
            CheckTokenMembership(
                Some(imp_token),
                PSID(sid_buf.as_mut_ptr().cast()),
                &mut is_member,
            )
        }
        .is_ok()
            && is_member.as_bool()
    }

    fn read_token_user_buf(token: HANDLE) -> Option<Vec<u64>> {
        let mut needed: u32 = 0;
        // SAFETY: First call queries required buffer size for `TokenUser`.
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return None;
        }
        let words = (needed as usize).div_ceil(size_of::<u64>());
        let mut buf = vec![0u64; words];
        // SAFETY: `buf` is 8-byte aligned and holds at least `needed` bytes.
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr() as *mut c_void),
                (words * size_of::<u64>()) as u32,
                &mut needed,
            )
        }
        .ok()?;
        Some(buf)
    }

    fn server_user_buf() -> Option<&'static [u64]> {
        static SERVER_USER_BUF: OnceLock<Option<Vec<u64>>> = OnceLock::new();
        SERVER_USER_BUF
            .get_or_init(|| {
                let mut self_tok = HANDLE::default();
                // SAFETY: Queries current process token once to cache its immutable user SID.
                if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut self_tok) }
                    .is_err()
                {
                    return None;
                }
                let self_guard = OwnedHandle(self_tok);
                read_token_user_buf(self_guard.0)
            })
            .as_deref()
    }

    fn token_matches_server_user(client_token: HANDLE) -> bool {
        let (Some(client_buf), Some(self_buf)) =
            (read_token_user_buf(client_token), server_user_buf())
        else {
            return false;
        };
        // SAFETY: Both buffers were populated by `GetTokenInformation(..., TokenUser, ...)` and stay live here.
        let client_sid = unsafe { (*(client_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        let self_sid = unsafe { (*(self_buf.as_ptr() as *const TOKEN_USER)).User.Sid };
        // SAFETY: Compares two valid SID pointers backed by `client_buf` and `self_buf`.
        unsafe { EqualSid(client_sid, self_sid) }.is_ok()
    }

    fn current_thread_can_impersonate_fs() -> bool {
        let mut thread_tok = HANDLE::default();
        // SAFETY: Opens current thread's impersonation token.
        if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut thread_tok) }
            .is_err()
        {
            return false;
        }
        let guard = OwnedHandle(thread_tok);
        let mut level = SECURITY_IMPERSONATION_LEVEL::default();
        let mut ret_len: u32 = 0;
        // SAFETY: Queries impersonation level into stack variable.
        if unsafe {
            GetTokenInformation(
                guard.0,
                TokenImpersonationLevel,
                Some((&mut level as *mut SECURITY_IMPERSONATION_LEVEL).cast()),
                size_of::<SECURITY_IMPERSONATION_LEVEL>() as u32,
                &mut ret_len,
            )
        }
        .is_err()
        {
            return false;
        }
        level == SecurityImpersonation || level == SecurityDelegation
    }

    fn duplicate_client_pid_token(
        pipe: HANDLE,
        for_fs_impersonation: bool,
    ) -> std::io::Result<OwnedHandle> {
        let mut client_pid: u32 = 0;
        // SAFETY: Retrieves kernel-tracked PID of the local process connected to `pipe`.
        unsafe { GetNamedPipeClientProcessId(pipe, &mut client_pid) }.map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("GetNamedPipeClientProcessId failed: {e}"),
            )
        })?;
        if client_pid == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "invalid client PID",
            ));
        }
        // SAFETY: Opens connected local client process with minimal query-only access.
        let proc_raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, client_pid) }
            .map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("OpenProcess({client_pid}) failed: {e}"),
                )
            })?;
        let proc_guard = OwnedHandle(proc_raw);

        let mut primary_tok = HANDLE::default();
        // SAFETY: Queries client process primary token.
        unsafe {
            OpenProcessToken(
                proc_guard.0,
                TOKEN_QUERY | TOKEN_DUPLICATE,
                &mut primary_tok,
            )
        }
        .map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("OpenProcessToken failed: {e}"),
            )
        })?;
        let primary_guard = OwnedHandle(primary_tok);

        let mut imp_tok = HANDLE::default();
        if for_fs_impersonation {
            // SAFETY: Duplicates primary token at SecurityImpersonation level for OS ACL checks.
            unsafe {
                DuplicateTokenEx(
                    primary_guard.0,
                    TOKEN_IMPERSONATE | TOKEN_QUERY,
                    None,
                    SecurityImpersonation,
                    TokenImpersonation,
                    &mut imp_tok,
                )
            }
            .map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("DuplicateTokenEx failed: {e}"),
                )
            })?;
        } else {
            // SAFETY: Creates a SecurityIdentification duplicate for `CheckTokenMembership` / `TokenUser`.
            unsafe { DuplicateToken(primary_guard.0, SecurityIdentification, &mut imp_tok) }
                .map_err(|e| {
                    std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("DuplicateToken failed: {e}"),
                    )
                })?;
        }
        Ok(OwnedHandle(imp_tok))
    }

    /// Queries whether the current server process itself holds elevated Admin or LocalSystem rights (cached).
    /// Fails closed (`true`) if the query fails so impersonation is enforced rather than skipped.
    fn query_server_is_elevated() -> bool {
        static SERVER_IS_ELEVATED: OnceLock<bool> = OnceLock::new();
        *SERVER_IS_ELEVATED.get_or_init(|| {
            let mut self_tok = HANDLE::default();
            // SAFETY: Opens current process primary token for elevation inspection.
            if unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY | TOKEN_DUPLICATE,
                    &mut self_tok,
                )
            }
            .is_err()
            {
                return true;
            }
            let self_guard = OwnedHandle(self_tok);
            let mut imp_tok = HANDLE::default();
            // SAFETY: Creates SecurityIdentification duplicate for `CheckTokenMembership`.
            if unsafe { DuplicateToken(self_guard.0, SecurityIdentification, &mut imp_tok) }
                .is_err()
            {
                return true;
            }
            let imp_guard = OwnedHandle(imp_tok);
            token_has_well_known_sid(imp_guard.0, WinBuiltinAdministratorsSid)
                || token_has_well_known_sid(imp_guard.0, WinLocalSystemSid)
        })
    }

    /// Queries the connected client's identity. Must be called AFTER at least one `ReadFile`
    /// so `ImpersonateNamedPipeClient` can succeed when the client allows impersonation.
    fn query_pipe_client_context(pipe: HANDLE) -> PipeClientContext {
        let server_is_elevated = query_server_is_elevated();

        // Path 1: Try pipe impersonation (succeeds after first ReadFile for non-anonymous clients).
        let mut token_opt: Option<OwnedHandle> = None;
        let mut can_pipe_impersonate = false;
        // SAFETY: `RevertGuard` guarantees `RevertToSelf()` runs on every exit path.
        if unsafe { ImpersonateNamedPipeClient(pipe) }.is_ok() {
            let guard = RevertGuard;
            let mut thread_tok = HANDLE::default();
            if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut thread_tok) }
                .is_ok()
            {
                can_pipe_impersonate = current_thread_can_impersonate_fs();
                token_opt = Some(OwnedHandle(thread_tok));
            }
            drop(guard);
        }

        // Path 2: Fallback for clients opened with `SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS`.
        if token_opt.is_none() {
            token_opt = duplicate_client_pid_token(pipe, false).ok();
        }

        let Some(tok) = token_opt else {
            return PipeClientContext {
                is_elevated: false,
                is_same_user: false,
                is_interactive: false,
                server_is_elevated,
                can_pipe_impersonate: false,
                pipe_handle: pipe,
            };
        };

        let is_elevated = token_has_well_known_sid(tok.0, WinBuiltinAdministratorsSid)
            || token_has_well_known_sid(tok.0, WinLocalSystemSid);
        let is_same_user = token_matches_server_user(tok.0);
        let is_interactive = token_has_well_known_sid(tok.0, WinInteractiveSid);

        PipeClientContext {
            is_elevated,
            is_same_user,
            is_interactive,
            server_is_elevated,
            can_pipe_impersonate,
            pipe_handle: pipe,
        }
    }

    /// Synchronous Named Pipe client used by non-elevated `app-gui` and `app-cli es`.
    pub struct IpcClient {
        pipe: OwnedHandle,
        io_event: OwnedHandle,
        io_lock: Mutex<()>,
    }

    impl IpcClient {
        pub fn connect_default() -> Result<Self> {
            Self::connect(DEFAULT_PIPE_NAME, 250)
        }

        pub fn connect(pipe_name: &str, timeout_ms: u32) -> Result<Self> {
            let wide = to_wide_null(pipe_name);
            // Explicitly request only read/write data + attributes (no FILE_CREATE_PIPE_INSTANCE)
            // and enforce SECURITY_ANONYMOUS so a rogue pipe server cannot impersonate this client.
            let desired_access = FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0;
            let flags = FILE_ATTRIBUTE_NORMAL
                | FILE_FLAG_OVERLAPPED
                | SECURITY_SQOS_PRESENT
                | SECURITY_ANONYMOUS;

            for _ in 0..3 {
                // SAFETY: Opens existing Named Pipe with minimal client rights and anonymous SQOS.
                let res = unsafe {
                    CreateFileW(
                        PCWSTR(wide.as_ptr()),
                        desired_access,
                        FILE_SHARE_NONE,
                        None,
                        OPEN_EXISTING,
                        flags,
                        None,
                    )
                };
                match res {
                    Ok(h) => {
                        let io_event = create_manual_event()?;
                        return Ok(Self {
                            pipe: OwnedHandle(h),
                            io_event,
                            io_lock: Mutex::new(()),
                        });
                    }
                    Err(e) => {
                        let code = win_err_code(&e);
                        if code == ERROR_PIPE_BUSY.0 {
                            // SAFETY: Waits briefly for server to spawn next pipe instance.
                            let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), timeout_ms) };
                            continue;
                        }
                        if code == ERROR_FILE_NOT_FOUND.0 {
                            return Err(IpcError::ServiceUnavailable(pipe_name.to_string()));
                        }
                        return Err(IpcError::ServiceUnavailable(format!("{pipe_name} ({e})")));
                    }
                }
            }
            Err(IpcError::ServiceUnavailable(pipe_name.to_string()))
        }

        pub fn request(&self, req: &IpcRequest) -> Result<IpcResponse> {
            let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
            let framed = encode_request_framed(req);
            write_framed_overlapped(
                self.pipe.0,
                self.io_event.0,
                &framed,
                MAX_REQUEST_FRAME_BYTES,
                CLIENT_WRITE_TIMEOUT_MS,
                None,
            )?;
            let raw_resp = read_frame_overlapped(
                self.pipe.0,
                self.io_event.0,
                MAX_FRAME_BYTES,
                CLIENT_READ_TIMEOUT_MS,
                SERVER_FRAME_BODY_TIMEOUT_MS,
                None,
            )?;
            decode_response(&raw_resp)
        }
    }

    /// Server-side Named Pipe instance accepting one local client connection with hardened DACL access.
    pub struct PipeServerInstance {
        pipe: OwnedHandle,
    }

    impl PipeServerInstance {
        /// Creates a new Named Pipe instance accessible by LocalSystem, Administrators, and Authenticated Users
        /// (without `FILE_CREATE_PIPE_INSTANCE` for `AU`, and rejecting remote SMB clients).
        pub fn create(pipe_name: &str) -> Result<Self> {
            Self::create_internal(pipe_name, false)
        }

        /// Creates the initial Named Pipe instance with `FILE_FLAG_FIRST_PIPE_INSTANCE` so startup
        /// fails closed if another process already squatted the pipe name.
        pub fn create_first(pipe_name: &str) -> Result<Self> {
            Self::create_internal(pipe_name, true)
        }

        fn compiled_pipe_sd() -> Result<*mut c_void> {
            struct StaticSd(usize);
            // SAFETY: Process-lifetime immutable self-relative security descriptor from static SDDL.
            unsafe impl Send for StaticSd {}
            unsafe impl Sync for StaticSd {}

            static PIPE_SD: OnceLock<std::result::Result<StaticSd, String>> = OnceLock::new();
            let entry = PIPE_SD.get_or_init(|| {
                let sddl = to_wide_null(PIPE_DACL_SDDL);
                let mut sd = PSECURITY_DESCRIPTOR::default();
                // SAFETY: Parses static hardened SDDL string into a LocalAlloc security descriptor.
                unsafe {
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        PCWSTR(sddl.as_ptr()),
                        SDDL_REVISION_1,
                        &mut sd,
                        None,
                    )
                }
                .map_err(|e| format!("SDDL conversion failed: {e}"))?;
                Ok(StaticSd(sd.0 as usize))
            });
            match entry {
                Ok(sd) => Ok(sd.0 as *mut c_void),
                Err(msg) => Err(std::io::Error::other(msg.clone()).into()),
            }
        }

        fn create_internal(pipe_name: &str, first_instance: bool) -> Result<Self> {
            let wide_name = to_wide_null(pipe_name);
            let sd_ptr = Self::compiled_pipe_sd()?;

            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd_ptr,
                bInheritHandle: false.into(),
            };

            let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
            if first_instance {
                open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
            }
            let pipe_mode =
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

            // SAFETY: Creates overlapped local-only duplex Named Pipe with cached hardened DACL.
            let handle = unsafe {
                CreateNamedPipeW(
                    PCWSTR(wide_name.as_ptr()),
                    open_mode,
                    pipe_mode,
                    PIPE_UNLIMITED_INSTANCES,
                    PIPE_BUFFER_BYTES,
                    PIPE_BUFFER_BYTES,
                    0,
                    Some(&sa),
                )
            };

            if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(Self {
                pipe: OwnedHandle(handle),
            })
        }

        /// Blocks until a client connects to this pipe instance.
        pub fn accept(&self) -> Result<()> {
            let io_event = create_manual_event()?;
            let mut overlapped = OVERLAPPED {
                hEvent: io_event.0,
                ..Default::default()
            };
            // SAFETY: Overlapped wait for incoming client connection on owned server pipe.
            match unsafe { ConnectNamedPipe(self.pipe.0, Some(&mut overlapped)) } {
                Ok(()) => Ok(()),
                Err(e) if win_err_code(&e) == ERROR_PIPE_CONNECTED.0 => Ok(()),
                Err(e) if win_err_code(&e) == ERROR_IO_PENDING.0 => {
                    let _ =
                        wait_overlapped_io(self.pipe.0, io_event.0, &overlapped, INFINITE, None)?;
                    Ok(())
                }
                Err(e) => Err(std::io::Error::other(e.to_string()).into()),
            }
        }

        /// Waits for a client connection, returning `Ok(true)` when connected or `Ok(false)` when `cancel` is triggered.
        pub fn accept_cancellable(&self, cancel: &PipeCancelToken) -> Result<bool> {
            if cancel.is_cancelled() {
                return Ok(false);
            }
            let io_event = create_manual_event()?;
            let mut overlapped = OVERLAPPED {
                hEvent: io_event.0,
                ..Default::default()
            };
            // SAFETY: Overlapped wait racing client connection against `cancel` event.
            match unsafe { ConnectNamedPipe(self.pipe.0, Some(&mut overlapped)) } {
                Ok(()) => Ok(true),
                Err(e) if win_err_code(&e) == ERROR_PIPE_CONNECTED.0 => Ok(true),
                Err(e) if win_err_code(&e) == ERROR_IO_PENDING.0 => {
                    match wait_overlapped_io(
                        self.pipe.0,
                        io_event.0,
                        &overlapped,
                        INFINITE,
                        Some(cancel),
                    ) {
                        Ok(_) => Ok(true),
                        Err(IpcError::Io(ref ioe))
                            if ioe.kind() == std::io::ErrorKind::Interrupted =>
                        {
                            Ok(false)
                        }
                        Err(err) => Err(err),
                    }
                }
                Err(e) => Err(std::io::Error::other(e.to_string()).into()),
            }
        }

        /// Returns whether the currently connected client runs as elevated Administrators or LocalSystem.
        pub fn is_client_elevated(&self) -> bool {
            query_pipe_client_context(self.pipe.0).is_elevated
        }

        /// Serves request/response frames until the client disconnects.
        pub fn serve_loop<F>(self, mut handler: F)
        where
            F: FnMut(IpcRequest) -> IpcResponse,
        {
            self.serve_loop_with_client_ctx(None, move |req, _ctx| handler(req));
        }

        /// Backward-compatible cancellable loop passing `is_elevated: bool` to the handler.
        pub fn serve_loop_cancellable<F>(self, cancel: Option<&PipeCancelToken>, mut handler: F)
        where
            F: FnMut(IpcRequest, bool) -> IpcResponse,
        {
            self.serve_loop_with_client_ctx(cancel, move |req, ctx| handler(req, ctx.is_elevated));
        }

        /// Serves request/response frames with bounded timeouts, cancellation support, and full
        /// `PipeClientContext` queried AFTER the first `ReadFile` completes.
        pub fn serve_loop_with_client_ctx<F>(self, cancel: Option<&PipeCancelToken>, mut handler: F)
        where
            F: FnMut(IpcRequest, &PipeClientContext) -> IpcResponse,
        {
            self.serve_loop_raw_with_client_ctx(cancel, move |req, ctx| {
                RawOrTypedResponse::Typed(handler(req, ctx))
            });
        }

        /// Like [`serve_loop_with_client_ctx`] but allows handlers to return pre-framed raw bytes
        /// (used for zero-copy `TAG_RESP_SEARCH_V2` serialization directly from borrowed index views).
        pub fn serve_loop_raw_with_client_ctx<F>(
            self,
            cancel: Option<&PipeCancelToken>,
            mut handler: F,
        ) where
            F: FnMut(IpcRequest, &PipeClientContext) -> RawOrTypedResponse,
        {
            let Ok(io_event) = create_manual_event() else {
                let _ = unsafe { DisconnectNamedPipe(self.pipe.0) };
                return;
            };
            let mut client_ctx: Option<PipeClientContext> = None;

            loop {
                if cancel.is_some_and(PipeCancelToken::is_cancelled) {
                    break;
                }
                let raw_req = match read_frame_overlapped(
                    self.pipe.0,
                    io_event.0,
                    MAX_REQUEST_FRAME_BYTES,
                    SERVER_IDLE_READ_TIMEOUT_MS,
                    SERVER_FRAME_BODY_TIMEOUT_MS,
                    cancel,
                ) {
                    Ok(buf) => buf,
                    Err(IpcError::FrameTooLarge) => {
                        let err_resp = IpcResponse::Error {
                            message: format!(
                                "IPC request frame exceeds maximum size ({MAX_REQUEST_FRAME_BYTES} bytes)"
                            ),
                        };
                        let framed = encode_response_framed(&err_resp);
                        if write_framed_overlapped(
                            self.pipe.0,
                            io_event.0,
                            &framed,
                            MAX_FRAME_BYTES,
                            SERVER_WRITE_TIMEOUT_MS,
                            cancel,
                        )
                        .is_ok()
                        {
                            // Drain any unread request payload until client closes (or 250 ms)
                            // so DisconnectNamedPipe doesn't discard our Error frame mid-flight.
                            drain_until_eof_or_deadline(
                                self.pipe.0,
                                io_event.0,
                                Duration::from_millis(250),
                                cancel,
                            );
                        }
                        break;
                    }
                    Err(_) => break,
                };

                // Query client security context AFTER first ReadFile so ImpersonateNamedPipeClient works!
                let ctx = client_ctx.get_or_insert_with(|| query_pipe_client_context(self.pipe.0));

                let encoded = match decode_request(&raw_req) {
                    Ok(req) => match handler(req, ctx) {
                        RawOrTypedResponse::Typed(resp) => encode_response_framed(&resp),
                        RawOrTypedResponse::Framed(raw) => raw,
                    },
                    Err(e) => encode_response_framed(&IpcResponse::Error {
                        message: e.to_string(),
                    }),
                };
                let frame_to_send = if encoded.len() - 4 > MAX_FRAME_BYTES {
                    let err_resp = IpcResponse::Error {
                        message: format!(
                            "IPC response frame exceeds maximum size ({} > {MAX_FRAME_BYTES} bytes); reduce query limit",
                            encoded.len() - 4
                        ),
                    };
                    encode_response_framed(&err_resp)
                } else {
                    encoded
                };

                if write_framed_overlapped(
                    self.pipe.0,
                    io_event.0,
                    &frame_to_send,
                    MAX_FRAME_BYTES,
                    SERVER_WRITE_TIMEOUT_MS,
                    cancel,
                )
                .is_err()
                {
                    break;
                }
            }
            // SAFETY: Cleanly disconnects server side before closing handle on drop.
            let _ = unsafe { DisconnectNamedPipe(self.pipe.0) };
        }

        #[cfg(test)]
        pub(crate) fn raw_handle(&self) -> HANDLE {
            self.pipe.0
        }
    }
}

#[cfg(windows)]
pub use win_pipe::{
    ClientImpersonationToken, IpcClient, PIPE_DACL_SDDL, PipeCancelToken, PipeClientContext,
    PipeServerInstance, RawOrTypedResponse, ThreadImpersonationGuard,
};

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::wire::{IpcRequest, IpcResponse, MAX_FRAME_BYTES, MAX_REQUEST_FRAME_BYTES};
    use std::io::Write;
    use std::time::{Duration, Instant};

    #[test]
    fn test_real_win32_named_pipe_roundtrip_and_same_user_context() {
        let pipe_name = format!(r"\\.\pipe\rust-everything-test-rt-{}", std::process::id());
        let server =
            PipeServerInstance::create_first(&pipe_name).expect("create first server pipe");

        let handle = std::thread::spawn(move || {
            server.accept().expect("accept client");
            server.serve_loop_with_client_ctx(None, |req, ctx| {
                // Same process client must ALWAYS be recognized as same_user.
                assert!(
                    ctx.is_same_user,
                    "expected is_same_user=true for same process"
                );
                assert!(ctx.is_authorized_local_user());
                match req {
                    IpcRequest::Ping => IpcResponse::Pong {
                        version: "1.0.0".into(),
                        service_pid: 1234,
                        total_entries: 99_999,
                        volume_count: 2,
                        index_version: 5,
                    },
                    _ => IpcResponse::Ack {
                        message: "ok".into(),
                    },
                }
            });
        });

        let client = IpcClient::connect(&pipe_name, 1000).expect("connect client");
        let resp = client.request(&IpcRequest::Ping).expect("ping roundtrip");
        assert_eq!(
            resp,
            IpcResponse::Pong {
                version: "1.0.0".into(),
                service_pid: 1234,
                total_entries: 99_999,
                volume_count: 2,
                index_version: 5,
            }
        );
        drop(client);
        handle.join().unwrap();
    }

    #[test]
    fn test_first_pipe_instance_rejects_duplicate_squat() {
        let pipe_name = format!(
            r"\\.\pipe\rust-everything-test-first-{}",
            std::process::id()
        );
        let first = PipeServerInstance::create_first(&pipe_name).expect("first instance");
        assert!(PipeServerInstance::create_first(&pipe_name).is_err());
        drop(first);
    }

    #[test]
    fn test_pipe_dacl_excludes_create_pipe_instance_for_au() {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_KERNEL_OBJECT,
        };
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        use windows::core::PWSTR;

        let pipe_name = format!(r"\\.\pipe\rust-everything-test-dacl-{}", std::process::id());
        let server = PipeServerInstance::create_first(&pipe_name).expect("create pipe");

        let mut sd = PSECURITY_DESCRIPTOR::default();
        // SAFETY: Queries the live kernel DACL applied to our Named Pipe handle.
        unsafe {
            GetSecurityInfo(
                server.raw_handle(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                Some(&mut sd),
            )
            .ok()
            .expect("GetSecurityInfo");
        }

        let mut sddl_ptr = PWSTR::null();
        // SAFETY: Formats kernel security descriptor back to SDDL string for inspection.
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut sddl_ptr,
                None,
            )
            .expect("ConvertSecurityDescriptorToStringSecurityDescriptorW");
        }
        let sddl_str = unsafe { sddl_ptr.to_string().expect("utf16") };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sddl_ptr.0.cast())));
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }

        assert!(
            sddl_str.contains("0x12019b;;;AU)") || sddl_str.contains("0x0012019b;;;AU)"),
            "unexpected pipe DACL SDDL: {sddl_str}"
        );
        assert!(
            !sddl_str.contains("GW;;;AU")
                && !sddl_str.contains("GA;;;AU")
                && !sddl_str.contains("FA;;;AU"),
            "AU must not have generic/full write access: {sddl_str}"
        );
        assert!(
            sddl_str.contains("GA;;;SY)") || sddl_str.contains("FA;;;SY)"),
            "SY must have full access: {sddl_str}"
        );
        assert!(
            sddl_str.contains("GA;;;BA)") || sddl_str.contains("FA;;;BA)"),
            "BA must have full access: {sddl_str}"
        );
    }

    #[test]
    fn test_accept_cancellable_unblocks_promptly() {
        let pipe_name = format!(
            r"\\.\pipe\rust-everything-test-cancel-{}",
            std::process::id()
        );
        let server = PipeServerInstance::create_first(&pipe_name).expect("create pipe");
        let cancel = PipeCancelToken::new().expect("cancel token");
        let cancel_bg = cancel.clone();

        let started = Instant::now();
        let t = std::thread::spawn(move || server.accept_cancellable(&cancel_bg));
        std::thread::sleep(Duration::from_millis(40));
        cancel.cancel();

        let accepted = t.join().unwrap().expect("accept_cancellable");
        assert!(!accepted, "cancelled accept must return Ok(false)");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "accept_cancellable took too long to unblock"
        );
    }

    #[test]
    fn test_oversized_response_returns_ipc_error_instead_of_disconnect() {
        let pipe_name = format!(
            r"\\.\pipe\rust-everything-test-bigresp-{}",
            std::process::id()
        );
        let server = PipeServerInstance::create_first(&pipe_name).expect("create pipe");

        let t = std::thread::spawn(move || {
            server.accept().expect("accept");
            server.serve_loop(|_| IpcResponse::Ack {
                message: "A".repeat(MAX_FRAME_BYTES + 128),
            });
        });

        let client = IpcClient::connect(&pipe_name, 1000).expect("connect");
        let resp = client
            .request(&IpcRequest::Ping)
            .expect("must receive Error frame");
        match resp {
            IpcResponse::Error { message } => {
                assert!(
                    message.contains("exceeds maximum size"),
                    "unexpected error: {message}"
                );
            }
            other => panic!("expected IpcResponse::Error, got {other:?}"),
        }
        drop(client);
        t.join().unwrap();
    }

    #[test]
    fn test_oversized_request_with_trailing_payload_still_delivers_error_frame() {
        let pipe_name = format!(
            r"\\.\pipe\rust-everything-test-bigreq-{}",
            std::process::id()
        );
        let server = PipeServerInstance::create_first(&pipe_name).expect("create pipe");

        let t = std::thread::spawn(move || {
            server.accept().expect("accept");
            server.serve_loop(|_| IpcResponse::Ack {
                message: "should not reach handler".into(),
            });
        });

        use std::os::windows::io::FromRawHandle;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_NONE,
            FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_ANONYMOUS,
            SECURITY_SQOS_PRESENT,
        };
        use windows::core::PCWSTR;
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(Some(0)).collect();
        let raw_h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                None,
            )
        }
        .expect("open raw client pipe");
        let mut raw_client = unsafe { std::fs::File::from_raw_handle(raw_h.0) };

        // Send an oversized length prefix PLUS 16 KiB of payload bytes (which remain in the inbound pipe buffer).
        // Server must drain inbound bytes instead of discarding the Error frame via immediate DisconnectNamedPipe!
        let bogus_len = (MAX_REQUEST_FRAME_BYTES as u32) + 1024;
        raw_client
            .write_all(&bogus_len.to_le_bytes())
            .expect("write len");
        raw_client
            .write_all(&vec![0xABu8; 16 * 1024])
            .expect("write trailing payload");
        raw_client.flush().ok();

        // Give server a tiny moment before reading so any premature DisconnectNamedPipe bug would reproduce reliably.
        std::thread::sleep(Duration::from_millis(20));

        let mut len_buf = [0u8; 4];
        std::io::Read::read_exact(&mut raw_client, &mut len_buf).expect("read error len");
        let resp_len = u32::from_le_bytes(len_buf) as usize;
        let mut resp_buf = vec![0u8; resp_len];
        std::io::Read::read_exact(&mut raw_client, &mut resp_buf).expect("read error payload");
        let resp = crate::wire::decode_response(&resp_buf).expect("decode error");
        assert!(matches!(resp, IpcResponse::Error { .. }));

        drop(raw_client);
        t.join().unwrap();
    }

    #[test]
    fn test_truncated_large_frame_header_does_not_hang_or_oom() {
        let pipe_name = format!(
            r"\\.\pipe\rust-everything-test-trunc-{}",
            std::process::id()
        );
        let server = PipeServerInstance::create_first(&pipe_name).expect("create pipe");
        let (tx, rx) = std::sync::mpsc::channel();

        let t = std::thread::spawn(move || {
            server.accept().expect("accept");
            let _ = tx.send(());
            server.serve_loop(|_| IpcResponse::Ack {
                message: "should not reach handler".into(),
            });
        });

        use std::os::windows::io::FromRawHandle;
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_SHARE_NONE,
            FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, OPEN_EXISTING, SECURITY_ANONYMOUS,
            SECURITY_SQOS_PRESENT,
        };
        use windows::core::PCWSTR;
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(Some(0)).collect();
        let raw_h = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                None,
            )
        }
        .expect("open raw client pipe");
        let mut raw_client = unsafe { std::fs::File::from_raw_handle(raw_h.0) };

        rx.recv().expect("server accepted");
        let claimed = MAX_REQUEST_FRAME_BYTES as u32;
        raw_client
            .write_all(&claimed.to_le_bytes())
            .expect("write len");
        raw_client.write_all(&[1u8; 10]).expect("write partial");
        drop(raw_client);

        t.join().unwrap();
    }

    #[test]
    fn test_uac_split_token_same_user_does_not_bypass_impersonation() {
        // Non-elevated server + same-user client -> runs directly without impersonation.
        let non_elev_srv =
            PipeClientContext::synthetic(false, true, true).with_server_elevated(false);
        assert_eq!(non_elev_srv.run_as_client(|| 42).unwrap(), 42);

        // Elevated server + non-elevated same-user client (UAC split-token!) MUST NOT skip impersonation;
        // without a live pipe handle it must fail closed with PermissionDenied.
        let split_token =
            PipeClientContext::synthetic(false, true, true).with_server_elevated(true);
        let err = split_token.run_as_client(|| 42).expect_err(
            "split-token same-user client on elevated server must not skip impersonation",
        );
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);

        // Elevated client on elevated server -> runs directly.
        let both_elev = PipeClientContext::synthetic(true, true, true).with_server_elevated(true);
        assert_eq!(both_elev.run_as_client(|| 99).unwrap(), 99);
    }
}
