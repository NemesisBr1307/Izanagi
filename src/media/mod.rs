pub mod fragment;
pub mod init;
pub mod preview_decoder;
pub mod remux;
pub mod samples;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// IDs de trilha estáveis em `init.mp4` e nos fragmentos `.m4s` (seção 8).
pub const TRACK_ID_VIDEO: u32 = 1;
pub const TRACK_ID_GAME_AUDIO: u32 = 2;
pub const TRACK_ID_DISCORD_AUDIO: u32 = 3;
pub const TRACK_ID_MIC_AUDIO: u32 = 4;
pub const TRACK_ID_MIX_AUDIO: u32 = 5;

/// Máscara de fontes disponíveis (`segments.source_mask`, seção 7.1).
pub const SOURCE_MASK_GAME: u8 = 1;
pub const SOURCE_MASK_DISCORD: u8 = 2;
pub const SOURCE_MASK_MIC: u8 = 4;
pub const SOURCE_MASK_MAX: u8 = 7;

/// Flags de amostra no `trun` (ISO/IEC 14496-12):
/// IDR / sync sample: `sample_depends_on = 2` (independent), `is_non_sync = 0`.
pub const SAMPLE_FLAG_SYNC_IDR: u32 = 0x0200_0000;
/// Amostra não-sync (P-frame): `sample_depends_on = 1`, `is_non_sync = 1`.
pub const SAMPLE_FLAG_NON_SYNC: u32 = 0x0101_0000;

/// Versão atual da caixa privada `uuid` dos fragmentos fMP4.
pub const FRAGMENT_METADATA_VERSION: u8 = 1;

/// Amostras iniciais e finais a ocultar por trilha de áudio na fronteira de um trecho.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackAudioTrim {
    pub start_samples: u32,
    pub end_samples: u32,
}

/// Mapa explícito de trims das quatro faixas AAC (seção 7.2: quatro entradas explícitas, inclusive zeros).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrimMap {
    pub game: TrackAudioTrim,
    pub discord: TrackAudioTrim,
    pub mic: TrackAudioTrim,
    pub mix: TrackAudioTrim,
}

impl AudioTrimMap {
    pub fn to_json(&self) -> Result<String, MediaError> {
        serde_json::to_string(self).map_err(|e| MediaError::InvalidMetadata(e.to_string()))
    }

    pub fn from_json(raw: &str) -> Result<Self, MediaError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "{}" {
            return Err(MediaError::InvalidMetadata(
                "audio_trim_json vazio ou sem as quatro faixas explícitas".to_string(),
            ));
        }
        // Exige explicitamente as quatro chaves presentes no objeto JSON (sem defaults implícitos).
        let value: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| MediaError::InvalidMetadata(e.to_string()))?;
        let obj = value.as_object().ok_or_else(|| {
            MediaError::InvalidMetadata("audio_trim_json deve ser um objeto JSON".to_string())
        })?;
        for key in ["game", "discord", "mic", "mix"] {
            if !obj.contains_key(key) {
                return Err(MediaError::InvalidMetadata(format!(
                    "audio_trim_json ausente para a trilha '{key}'"
                )));
            }
        }
        serde_json::from_value(value).map_err(|e| MediaError::InvalidMetadata(e.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaError {
    Io(String),
    Mp4Atom(String),
    InvalidBox(String),
    InvalidMetadata(String),
    InvalidFragment(String),
    DigestMismatch,
    Overflow,
}

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(m) => write!(f, "erro de E/S em mídia BMFF: {m}"),
            Self::Mp4Atom(m) => write!(f, "erro mp4-atom: {m}"),
            Self::InvalidBox(m) => write!(f, "caixa BMFF inválida: {m}"),
            Self::InvalidMetadata(m) => write!(f, "metadados de mídia inválidos: {m}"),
            Self::InvalidFragment(m) => write!(f, "fragmento fMP4 inválido: {m}"),
            Self::DigestMismatch => write!(f, "divergência de digest SHA-256 na caixa privada uuid"),
            Self::Overflow => write!(f, "overflow aritmético ao calcular tamanhos/offsets BMFF"),
        }
    }
}

impl std::error::Error for MediaError {}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

pub fn sha256_hex(data: &[u8]) -> String {
    bytes_to_hex(&sha256_bytes(data))
}

pub fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn hex_to_32_bytes(hex: &str) -> Result<[u8; 32], MediaError> {
    if hex.len() != 64 {
        return Err(MediaError::InvalidMetadata(format!(
            "hash SHA-256 hexadecimal deve ter 64 caracteres, recebeu {}",
            hex.len()
        )));
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = decode_hex_nibble(bytes[i * 2])?;
        let lo = decode_hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_hex_nibble(b: u8) -> Result<u8, MediaError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(MediaError::InvalidMetadata(
            "caractere hexadecimal inválido no SHA-256".to_string(),
        )),
    }
}

pub(crate) fn wrap_box_32(tag: &[u8; 4], body: &[u8]) -> Result<Vec<u8>, MediaError> {
    let total = 8usize.checked_add(body.len()).ok_or(MediaError::Overflow)?;
    let size32 = u32::try_from(total).map_err(|_| MediaError::Overflow)?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&size32.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    Ok(out)
}

pub use fragment::{
    build_fragment_m4s, build_synthetic_fragment_tracks, parse_and_verify_fragment_m4s,
    BuiltFragment, FragmentMetadataInput, FragmentPrivateMetadata, FragmentSample,
    ParsedTrackFragment, TrackFragmentData, VerifiedFragment,
};
pub use init::{
    build_init_segment, default_synthetic_aac_asc, default_synthetic_h264_sps_pps,
    validate_init_segment, InitSegmentConfig, ParsedInitInfo,
};
pub use remux::{
    build_unique_export_path, compute_co64_and_mdat_layout, derive_split_part_path,
    execute_remux_plan, format_export_timestamp_parts, format_local_timestamp_for_filename,
    inspect_exported_mp4, inspect_exported_mp4_bytes, parse_init_track_descriptors,
    plan_remux_selection, read_fragment_sample_index, sanitize_export_game_name,
    select_remux_candidate_sources, ExportedMp4Artifact, IndexedFragment, IndexedTrackFragment,
    IndexedTrackSample, InitTrackDescriptor, InspectedExportedMp4, InspectedExportedTrack,
    MdatLayout64, MultiRunStrategy, PlannedRunSlice, PreparedRemuxPlan, RemuxError,
    RemuxOutputReport, RemuxPlanSummary, RemuxSourceFragment, REMUX_PLAN_POSTROLL_MS,
    REMUX_PLAN_PREROLL_MS, REMUX_STREAM_BUFFER_BYTES,
};
pub use preview_decoder::{
    avcc_sample_to_annex_b, compute_preview_target_size, estimate_indexed_fragment_bytes,
    extract_avcc_from_init_mp4, nv12_to_rgba_scaled, nv12_to_rgba_scaled_into, AvcDecoderConfig,
    DecodedPreviewFrame, FragmentIndexCache, PreviewDecodeError, PreviewFramePacer,
    PreviewPlaybackClock, PreviewSegmentSource, SessionMediaLayout, SessionVideoReader,
    DEFAULT_FRAGMENT_CACHE_MAX_BYTES, DEFAULT_PREVIEW_FRAME_INTERVAL_MS,
    DEFAULT_PREVIEW_IDLE_RELEASE_SECS, DEFAULT_PREVIEW_MAX_FPS, DEFAULT_PREVIEW_MAX_HEIGHT,
    DEFAULT_PREVIEW_MAX_WIDTH,
};
pub use samples::{
    annex_b_to_avcc, avcc_contains_idr, extract_sps_pps_from_annex_b, parse_annex_b_nalus,
    prepend_annex_b_sps_pps_if_missing, pts_90k_to_48k, pts_90k_to_ms,
    publish_sealed_five_track_segment, publish_sealed_video_segment, AudioFragmentSegmenter,
    AvccAccessUnit, H264NalUnit, NormalizedVideoTimestamp, SealedVideoSegment,
    VideoAssemblerConfig, VideoFragmentAssembler, VideoTimestampSequencer,
    DEFAULT_SEGMENT_DURATION_90K, DEFAULT_SEGMENT_DURATION_MS, NAL_TYPE_AUD, NAL_TYPE_IDR_SLICE,
    NAL_TYPE_NON_IDR_SLICE, NAL_TYPE_PPS, NAL_TYPE_SEI, NAL_TYPE_SPS, STATIC_MENU_CADENCE_90K,
    STATIC_MENU_CADENCE_HNS,
};
