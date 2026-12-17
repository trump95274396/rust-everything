pub mod transport;
pub mod wire;

pub use transport::{DEFAULT_PIPE_NAME, IpcError, Result};
#[cfg(windows)]
pub use transport::{IpcClient, PipeServerInstance};
pub use wire::{IpcRequest, IpcResponse, IpcRow, IpcVolumeStat, decode_request, decode_response, encode_request, encode_response};
