pub mod audio;
pub mod capture;
pub mod daemon;
pub mod detect;
pub mod encode;
mod icon;
pub mod ipc;
pub mod logging;
pub mod media;
pub mod store;
pub mod ui;

pub use capture::{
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

pub const APP_NAME: &str = "Izanagi";
pub const PROTOCOL_VERSION: u32 = 1;

/// Identificador estendido de 16 bytes para a caixa BMFF privada `uuid` dos fragmentos fMP4
/// (sem dados pessoais nem eventos de voz; removida na exportação).
pub const IZANAGI_FRAGMENT_UUID: [u8; 16] = [
    0x69, 0x7A, 0x61, 0x6E, 0x61, 0x67, 0x69, 0x2D, 0x66, 0x72, 0x61, 0x67, 0x2D, 0x76, 0x31, 0x00,
];

/// Preenche `dest` com bytes aleatórios criptograficamente seguros via `BCryptGenRandom`
/// (`BCRYPT_USE_SYSTEM_PREFERRED_RNG`). Falha na geração aborta a operação.
pub fn fill_secure_random(dest: &mut [u8]) -> Result<(), CaptureError> {
    if dest.is_empty() {
        return Ok(());
    }

    #[cfg(windows)]
    {
        use windows::Win32::Security::Cryptography::{
            BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        };

        let status = unsafe { BCryptGenRandom(None, dest, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        status
            .ok()
            .map_err(|err| CaptureError::CryptoRngFailed(err.to_string()))
    }

    #[cfg(not(windows))]
    {
        let _ = dest;
        Err(CaptureError::UnsupportedPlatform)
    }
}

/// Gera UUID v4 RFC 4122 (versão 4 e variante 10xx ajustadas) a partir de `BCryptGenRandom`.
pub fn generate_uuid_v4() -> Result<String, CaptureError> {
    let mut bytes = [0u8; 16];
    fill_secure_random(&mut bytes)?;

    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;

    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

/// Gera uma chave de requisição aleatória de 128 bits em hexadecimal minúsculo.
pub fn generate_request_key_hex() -> Result<String, CaptureError> {
    let mut bytes = [0u8; 16];
    fill_secure_random(&mut bytes)?;

    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}
