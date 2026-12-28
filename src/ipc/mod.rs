pub mod pipe;
pub mod protocol;

pub use pipe::{
    allow_set_foreground_for_pid, default_pipe_name, spawn_ui_process_isolated,
    HandleListAttributeGuard, NamedPipeClient, NamedPipeServer, NamedPipeServerConfig, PipeError,
    SpawnedUiProcess, UiSpawnArgs, MIN_PIPE_INSTANCES,
};
pub use protocol::{
    decode_frame, encode_frame, DaemonStatusSnapshot, IpcCommand, IpcEnvelope, IpcError,
    IpcErrorCode, IpcResponse, IpcResponsePayload, IpcRouter, IpcSessionState, OptionalService,
    MAX_IPC_FRAME_BYTES,
};
