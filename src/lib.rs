pub use izanagi_core::{
    audio, capture, detect, encode, engine, fill_secure_random, generate_request_key_hex,
    generate_uuid_v4, logging, platform, sources, store, APP_NAME, DISCORD_RPC_COMPILED,
    DRIVE_COMPILED, IZANAGI_FRAGMENT_UUID, PROTOCOL_VERSION,
};

pub mod daemon;
mod icon;
pub mod ipc;
pub mod media;
pub mod ui;

pub use izanagi_core::capture::{
    compute_nv12_output_dimensions, compute_sparse_sample_points, compute_ultrawide_16_9_crop,
    copy_bgra_rows_with_pitch, is_bgra_sample_all_zero, is_wgc_yellow_border_mandatory,
    mft_matches_vendor, plan_gpu_bgra_to_nv12, plan_gpu_thumbnail_160x90, probe_capabilities,
    select_h264_encoder_candidates, vendor_name, verify_win32_mf_bindings_compile, Capabilities,
    CapabilityProbeStatus, CaptureError, CaptureHealthAction, CaptureHealthMonitor,
    CapturePauseTrigger, CaptureSource, CaptureSourceKind, CapturedFrameMeta, CapturedGpuFrame,
    CropRect, EncodedH264Packet, EncoderCandidate, EncoderMode, GpuAdapterInfo, GpuConvertPlan,
    GpuLuid, H264EncoderConfig, H264EncoderInfo, InitialZeroFrameDetector, MfH264Encoder,
    ThumbnailDownscalePlan, ThumbnailGpuPollOutcome, ThumbnailGpuSubmitOutcome, ThumbnailSlotMeta,
    VideoEncoderInfo, WgcCaptureConfig, WgcCaptureEvent, WgcStartInfo, WgcWindowCapturer,
    Win32WindowHealthProbe, WindowDisplayAffinityKind, WindowHealthProbe, WindowHealthSnapshot,
    DEFAULT_H264_BITRATE_BPS, DEFAULT_SEGMENT_DURATION_SECS, THUMBNAIL_HEIGHT,
    THUMBNAIL_STAGING_SLOT_COUNT, THUMBNAIL_WIDTH, WINDOW_UNAVAILABLE_DIAGNOSTIC,
};
