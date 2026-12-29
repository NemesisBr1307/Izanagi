pub mod pipe;
pub mod protocol;

pub use pipe::{
    allow_set_foreground_for_pid, default_pipe_name, spawn_ui_process_isolated,
    HandleListAttributeGuard, NamedPipeClient, NamedPipeServer, NamedPipeServerConfig, PipeError,
    SpawnedUiProcess, UiSpawnArgs, MIN_PIPE_INSTANCES,
};
pub use protocol::{
    cancel_export_job, decode_frame, encode_frame, execute_queued_export_job,
    finalize_save_last_with_open_tail, DaemonStatusSnapshot, IpcCommand, IpcEnvelope, IpcError,
    IpcErrorCode, IpcResponse, IpcResponsePayload, IpcRouter, IpcSessionState, OptionalService,
    PreviewBatchItem, SessionSegmentMedia, SuggestedGameAction, SuggestedGameInfo,
    ThumbnailDescriptor, MAX_IPC_FRAME_BYTES, MAX_PREVIEW_BATCH_BASE64_BYTES,
};
