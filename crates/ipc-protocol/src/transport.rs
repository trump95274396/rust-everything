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
        IpcRequest, IpcResponse, MAX_FRAME_BYTES, decode_request, decode_response, encode_request,
        encode_response,
    };
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
        ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
        LocalFree,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_NONE, FlushFileBuffers, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows::core::PCWSTR;

    struct OwnedPipe(HANDLE);
    // SAFETY: Pipe handles are moved exclusively to worker threads, never shared unsynchronized.
    unsafe impl Send for OwnedPipe {}

    impl Drop for OwnedPipe {
        fn drop(&mut self) {
            if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: Exclusively owned Win32 pipe handle.
                let _ = unsafe { CloseHandle(self.0) };
            }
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

    fn write_frame(handle: HANDLE, payload: &[u8]) -> Result<()> {
        if payload.len() > MAX_FRAME_BYTES {
            return Err(IpcError::FrameTooLarge);
        }
        let len_prefix = (payload.len() as u32).to_le_bytes();
        write_all(handle, &len_prefix)?;
        write_all(handle, payload)?;
        // SAFETY: Ensures client receives complete response immediately.
        let _ = unsafe { FlushFileBuffers(handle) };
        Ok(())
    }

    fn read_frame(handle: HANDLE) -> Result<Vec<u8>> {
        let mut len_buf = [0u8; 4];
        read_exact(handle, &mut len_buf)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len > MAX_FRAME_BYTES {
            return Err(IpcError::FrameTooLarge);
        }
        let mut payload = vec![0u8; len];
        read_exact(handle, &mut payload)?;
        Ok(payload)
    }

    fn write_all(handle: HANDLE, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let mut written: u32 = 0;
            // SAFETY: Valid readable byte slice and open pipe handle.
            unsafe { WriteFile(handle, Some(data), Some(&mut written), None) }
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            if written == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "pipe closed during write",
                )
                .into());
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    fn read_exact(handle: HANDLE, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let mut got: u32 = 0;
            // SAFETY: Valid writable byte slice and open pipe handle.
            let res = unsafe { ReadFile(handle, Some(buf), Some(&mut got), None) };
            match res {
                Ok(()) => {
                    if got == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "pipe EOF",
                        )
                        .into());
                    }
                    buf = &mut buf[got as usize..];
                }
                Err(e) if win_err_code(&e) == ERROR_BROKEN_PIPE.0 => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "broken pipe",
                    )
                    .into());
                }
                Err(e) => return Err(std::io::Error::other(e.to_string()).into()),
            }
        }
        Ok(())
    }

    /// Synchronous Named Pipe client used by non-elevated `app-gui` and `app-cli es`.
    pub struct IpcClient {
        pipe: OwnedPipe,
    }

    impl IpcClient {
        pub fn connect_default() -> Result<Self> {
            Self::connect(DEFAULT_PIPE_NAME, 250)
        }

        pub fn connect(pipe_name: &str, timeout_ms: u32) -> Result<Self> {
            let wide = to_wide_null(pipe_name);
            for _ in 0..3 {
                // SAFETY: Opens existing Named Pipe with standard read/write client access.
                let res = unsafe {
                    CreateFileW(
                        PCWSTR(wide.as_ptr()),
                        GENERIC_READ.0 | GENERIC_WRITE.0,
                        FILE_SHARE_NONE,
                        None,
                        OPEN_EXISTING,
                        FILE_ATTRIBUTE_NORMAL,
                        None,
                    )
                };
                match res {
                    Ok(h) => return Ok(Self { pipe: OwnedPipe(h) }),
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
                        return Err(IpcError::ServiceUnavailable(format!(
                            "{pipe_name} ({e})"
                        )));
                    }
                }
            }
            Err(IpcError::ServiceUnavailable(pipe_name.to_string()))
        }

        pub fn request(&self, req: &IpcRequest) -> Result<IpcResponse> {
            let encoded = encode_request(req);
            write_frame(self.pipe.0, &encoded)?;
            let raw_resp = read_frame(self.pipe.0)?;
            decode_response(&raw_resp)
        }
    }

    /// Server-side Named Pipe instance accepting one client connection with non-elevated DACL access.
    pub struct PipeServerInstance {
        pipe: OwnedPipe,
    }

    impl PipeServerInstance {
        /// Creates a new Named Pipe instance accessible by Authenticated Users, LocalSystem, and Administrators.
        pub fn create(pipe_name: &str) -> Result<Self> {
            let wide_name = to_wide_null(pipe_name);
            // Allow non-elevated interactive users (AU) to query our elevated/SYSTEM Windows Service!
            let sddl = to_wide_null("D:(A;;GRGW;;;AU)(A;;GRGW;;;SY)(A;;GRGW;;;BA)");
            let mut sd = PSECURITY_DESCRIPTOR::default();

            // SAFETY: Parses valid static SDDL string into a LocalAlloc security descriptor.
            let has_sd = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
            }
            .is_ok();

            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };

            // SAFETY: Creates duplex byte-stream Named Pipe instance with optional permissive DACL.
            let handle = unsafe {
                CreateNamedPipeW(
                    PCWSTR(wide_name.as_ptr()),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    64 * 1024,
                    64 * 1024,
                    0,
                    if has_sd { Some(&sa) } else { None },
                )
            };

            if has_sd && !sd.0.is_null() {
                // SAFETY: Frees security descriptor allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
                let _ = unsafe { LocalFree(Some(HLOCAL(sd.0))) };
            }

            if handle.is_invalid() || handle == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(Self {
                pipe: OwnedPipe(handle),
            })
        }

        /// Blocks until a client connects to this pipe instance.
        pub fn accept(&self) -> Result<()> {
            // SAFETY: Synchronous wait for incoming client connection on owned server pipe.
            match unsafe { ConnectNamedPipe(self.pipe.0, None) } {
                Ok(()) => Ok(()),
                Err(e) if win_err_code(&e) == ERROR_PIPE_CONNECTED.0 => Ok(()),
                Err(e) => Err(std::io::Error::other(e.to_string()).into()),
            }
        }

        /// Serves request/response frames until the client disconnects.
        pub fn serve_loop<F>(self, mut handler: F)
        where
            F: FnMut(IpcRequest) -> IpcResponse,
        {
            while let Ok(raw_req) = read_frame(self.pipe.0) {
                let resp = match decode_request(&raw_req) {
                    Ok(req) => handler(req),
                    Err(e) => IpcResponse::Error {
                        message: e.to_string(),
                    },
                };
                let encoded = encode_response(&resp);
                if write_frame(self.pipe.0, &encoded).is_err() {
                    break;
                }
            }
            // SAFETY: Cleanly disconnects server side before closing handle on drop.
            let _ = unsafe { DisconnectNamedPipe(self.pipe.0) };
        }
    }
}

#[cfg(windows)]
pub use win_pipe::{IpcClient, PipeServerInstance};

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::wire::{IpcRequest, IpcResponse};

    #[test]
    fn test_real_win32_named_pipe_roundtrip() {
        let pipe_name = format!(r"\\.\pipe\rust-everything-test-{}", std::process::id());
        let srv_name = pipe_name.clone();
        let server = PipeServerInstance::create(&srv_name).expect("create server pipe");

        let handle = std::thread::spawn(move || {
            server.accept().expect("accept client");
            server.serve_loop(|req| match req {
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
}
