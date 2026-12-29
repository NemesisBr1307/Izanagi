pub mod microphone;
pub mod mixer;
pub mod process_loopback;
pub mod resample;
pub mod vu;

use std::fmt;

/// Erros do subsistema de captura, resampling, mixagem e codificação AAC de áudio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    UnsupportedPlatform,
    InvalidConfig(String),
    ProcessLoopbackUnavailable(String),
    DeviceInvalidated(String),
    WasapiError(String),
    ResamplerError(String),
    AacQuadEncoderUnavailable(String),
    AacEncoderError(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                write!(f, "captura WASAPI/MF AAC nativa requer Windows 10/11 x64")
            }
            Self::InvalidConfig(msg) => write!(f, "configuração de áudio inválida: {msg}"),
            Self::ProcessLoopbackUnavailable(msg) => {
                write!(f, "Application Loopback por PID indisponível: {msg}")
            }
            Self::DeviceInvalidated(msg) => write!(f, "dispositivo de áudio invalidado: {msg}"),
            Self::WasapiError(msg) => write!(f, "erro WASAPI: {msg}"),
            Self::ResamplerError(msg) => write!(f, "erro no resampler adaptativo: {msg}"),
            Self::AacQuadEncoderUnavailable(msg) => {
                write!(f, "encoders AAC-LC quádruplos indisponíveis: {msg}")
            }
            Self::AacEncoderError(msg) => write!(f, "erro no encoder AAC-LC: {msg}"),
        }
    }
}

impl std::error::Error for AudioError {}

pub use microphone::{
    list_microphone_devices, ActiveMicTelemetry, CaptureDeviceInfo, MicMeterSample,
    MicrophoneCapturer, MicrophoneConfig, MicrophoneStatus, OnDemandMicMeter,
};
pub use mixer::{
    f32_stereo_to_pcm16_interleaved, AudioMixer48k, MixedAudioBlock, MixerTelemetry, PeakLimiter,
    DEFAULT_LIMITER_CEILING,
};
pub use vu::{
    apply_mic_gain_and_mute, classify_vu_band, dbfs_to_normalized, format_dbfs_readout,
    linear_to_dbfs, MicVuMeterState, VuBand, VU_CLIP_HOLD_MS, VU_CLIP_THRESHOLD_DBFS,
    VU_MIN_DBFS, VU_PEAK_DECAY_DB_PER_SEC, VU_PEAK_HOLD_MS, VU_YELLOW_THRESHOLD_DBFS,
};
pub use process_loopback::{
    collect_ancestor_pids, collect_descendant_pids, decode_pcm_packet_to_stereo_f32,
    deduplicate_process_tree_roots, resolve_audio_capture_mode, resolve_cross_source_overlap,
    snapshot_live_processes, AudioCaptureMode, AudioSourceKind, CapturedAudioEvent,
    OverlapResolution, PcmFormat, ProcessKey, ProcessLoopbackPool, ProcessSnapshotEntry,
    ProcessTreeSupervisor, ReconcilePlan, MAX_ROOTS_PER_SOURCE,
    WINDOWS_PROCESS_LOOPBACK_MIN_BUILD,
};
#[cfg(windows)]
pub use process_loopback::activate_process_loopback_client;
pub use resample::{
    AdaptiveResampler, DriftPiController, PacketTimingFlags, PullBlockOutcome, ResamplerConfig,
    ResamplerInterpolation, ResamplerStats, AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ,
    DEFAULT_F_CUTOFF, DEFAULT_OVERSAMPLING_FACTOR, DEFAULT_SINC_LEN, MAX_BUFFER_MS,
    MAX_CORRECTION_PPM, MAX_FIFO_FRAMES, MAX_STEP_PPM_PER_UPDATE, MIXER_BLOCK_FRAMES,
    PI_KI_PPM_PER_MS_S, PI_KP_PPM_PER_MS, PI_UPDATE_INTERVAL_FRAMES, PI_UPDATE_INTERVAL_MS,
    RATE_ESTIMATOR_WINDOW_100NS, TARGET_OCCUPANCY_FRAMES, TARGET_OCCUPANCY_MS,
};
