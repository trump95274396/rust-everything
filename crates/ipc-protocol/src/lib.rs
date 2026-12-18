pub mod transport;
pub mod wire;

pub use transport::{DEFAULT_PIPE_NAME, IpcError, Result};
#[cfg(windows)]
pub use transport::{
    IpcClient, PIPE_DACL_SDDL, PipeCancelToken, PipeClientContext, PipeServerInstance,
};
pub use wire::{
    IpcRequest, IpcResponse, IpcRow, IpcVolumeStat, MAX_EXCLUSION_RULES, MAX_FRAME_BYTES,
    MAX_REQUEST_FRAME_BYTES, decode_request, decode_response, encode_request, encode_response,
};
