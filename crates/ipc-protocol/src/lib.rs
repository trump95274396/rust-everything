pub mod transport;
pub mod wire;

pub use transport::{DEFAULT_PIPE_NAME, IpcError, Result};
#[cfg(windows)]
pub use transport::{
    ClientImpersonationToken, IpcClient, PIPE_DACL_SDDL, PipeCancelToken, PipeClientContext,
    PipeServerInstance, RawOrTypedResponse, ThreadImpersonationGuard,
};
pub use wire::{
    IPC_MATCH_CASE, IPC_MATCH_PATH, IPC_MATCH_REGEX, IPC_MATCH_WHOLE_WORD, IpcRequest, IpcResponse,
    IpcRow, IpcVolumeStat, MAX_EXCLUSION_RULES, MAX_FRAME_BYTES, MAX_REQUEST_FRAME_BYTES,
    decode_request, decode_response, encode_request, encode_response, encode_response_framed,
    encode_search_v2_framed_from_views,
};
