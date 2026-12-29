use crate::daemon::actor::BreakReason;
use crate::daemon::clock::{AUDIO_TIMESCALE_HZ, VIDEO_TIMESCALE_HZ};
use crate::media::{
    parse_and_verify_fragment_m4s, pts_90k_to_48k, pts_90k_to_ms, sha256_hex,
    validate_init_segment, wrap_box_32, AudioTrimMap, FragmentPrivateMetadata, MediaError,
    TrackAudioTrim, TRACK_ID_DISCORD_AUDIO, TRACK_ID_GAME_AUDIO, TRACK_ID_MIC_AUDIO,
    TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use crate::store::index::{ExportMode, SegmentRecord};
use crate::store::writer::ManagedBufferRoot;
use mp4_atom::{Any, Co64, Decode, Edts, Elst, FourCC, Header, ReadFrom};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Bloco máximo de cópia em streaming de `mdat` durante o remux (1 MiB, seção 8.1).
pub const REMUX_STREAM_BUFFER_BYTES: usize = 1024 * 1024;
/// Limite de tamanho para o snapshot temporário da cauda ativa no `SaveLast` (32 MiB, seção 8).
pub const MAX_TAIL_SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;
/// Escala de tempo do filme (`mvhd.timescale`) no MP4 exportado: 90 kHz (exato para vídeo e `elst` v1).
pub const EXPORT_MOVIE_TIMESCALE_HZ: u32 = VIDEO_TIMESCALE_HZ as u32;
/// `tkhd.flags = 0x000003` (track_enabled | track_in_movie, seção 8.1).
pub const EXPORT_TKHD_FLAGS: u32 = 0x0000_0003;
/// `tkhd.alternate_group = 0` em todas as trilhas exportadas (sem exclusividade de áudio em NLEs).
pub const EXPORT_ALTERNATE_GROUP: i16 = 0;

/// Estratégia de tratamento de múltiplos `run_no` (pausas deliberadas) na exportação.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultiRunStrategy {
    /// Compacta pausas deliberadas (`BreakReason::Focus`) em um único MP4 contínuo usando
    /// entradas `edts/elst` v1 + `audio_trim_json` por trecho.
    #[default]
    CompactWithElst,
    /// Fallback explícito (pronto já em B8 para homologação B10): gera um arquivo MP4 separado
    /// por trecho (`run_no`) evitando múltiplas entradas `elst` caso algum player/NLE apresente
    /// incompatibilidade.
    SplitByRunNo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemuxError {
    Io(String),
    Media(MediaError),
    InvalidRange(String),
    Expired(String),
    IncompatibleMultiRun(String),
    Cancelled,
    OutputAlreadyExists(String),
    Overflow,
}

impl std::fmt::Display for RemuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(m) => write!(f, "erro de E/S no remux: {m}"),
            Self::Media(e) => write!(f, "erro BMFF no remux: {e}"),
            Self::InvalidRange(m) => write!(f, "intervalo de corte inválido: {m}"),
            Self::Expired(m) => write!(f, "mídia necessária já expirou: {m}"),
            Self::IncompatibleMultiRun(m) => {
                write!(f, "trechos incompatíveis para junção contínua: {m}")
            }
            Self::Cancelled => write!(f, "exportação cancelada pelo usuário"),
            Self::OutputAlreadyExists(p) => {
                write!(
                    f,
                    "arquivo de saída já existe e sobrescrita é proibida: {p}"
                )
            }
            Self::Overflow => write!(f, "overflow aritmético ao calcular layout MP4 64-bit"),
        }
    }
}

impl std::error::Error for RemuxError {}

impl From<MediaError> for RemuxError {
    fn from(value: MediaError) -> Self {
        Self::Media(value)
    }
}

impl From<std::io::Error> for RemuxError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

/// Fonte de um fragmento `.m4s` usado no planejamento/remux (segmento `ready` ou snapshot de cauda).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemuxSourceFragment {
    pub segment_id: Option<i64>,
    pub seq: u32,
    pub run_no: u32,
    pub break_reason: BreakReason,
    pub start_ms: u64,
    pub end_ms: u64,
    pub audio_trims: AudioTrimMap,
    pub path: PathBuf,
    pub is_tail_snapshot: bool,
}

impl RemuxSourceFragment {
    pub fn from_segment_record(
        rec: &SegmentRecord,
        managed_root: &ManagedBufferRoot,
    ) -> Result<Self, RemuxError> {
        let path = managed_root
            .resolve_safe_rel_path(&rec.rel_path)
            .map_err(|e| RemuxError::Io(e.to_string()))?;
        let audio_trims = match rec.audio_trim_json.as_deref() {
            Some(raw) => AudioTrimMap::from_json(raw)?,
            None => AudioTrimMap::default(),
        };
        let break_reason = parse_break_reason(&rec.break_reason);
        Ok(Self {
            segment_id: Some(rec.segment_id),
            seq: rec.seq,
            run_no: rec.run_no,
            break_reason,
            start_ms: rec.start_ms,
            end_ms: rec.end_ms,
            audio_trims,
            path,
            is_tail_snapshot: false,
        })
    }
}

/// Amostra individual indexada a partir do `trun` de um `.m4s`, sem carregar payload em RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexedTrackSample {
    pub source_index: usize,
    pub file_offset: u64,
    pub size: u32,
    pub duration: u32,
    pub pts_track: u64,
    pub is_sync: bool,
}

/// Índice completo de uma trilha em um fragmento `.m4s`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedTrackFragment {
    pub track_id: u32,
    pub base_media_decode_time: u64,
    pub samples: Vec<IndexedTrackSample>,
}

/// Metadados de amostra lidos apenas do cabeçalho (`moof`/`uuid`) de um `.m4s`.
#[derive(Debug, Clone)]
pub struct IndexedFragment {
    pub source_index: usize,
    pub sequence_number: u32,
    pub metadata: FragmentPrivateMetadata,
    pub tracks: BTreeMap<u32, IndexedTrackFragment>,
}

/// Descritor de trilha extraído de `init.mp4` (`stsd` intacto + metadados de codec/dimensões).
#[derive(Debug, Clone)]
pub struct InitTrackDescriptor {
    pub track_id: u32,
    pub is_video: bool,
    pub timescale: u32,
    pub handler_type: [u8; 4],
    pub handler_name: String,
    pub width: u32,
    pub height: u32,
    /// Caixa `stsd` completa (incluindo cabeçalho de 8 bytes) copiada verbatim para o MP4 final.
    pub stsd_box: Vec<u8>,
}

/// Resumo de cada trecho (`run_no`) selecionado no plano de remux.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedRunSlice {
    pub run_no: u32,
    pub break_reason: BreakReason,
    pub actual_in_90k: u64,
    pub actual_out_90k: u64,
    pub actual_in_ms: u64,
    pub actual_out_ms: u64,
    pub duration_90k: u64,
    pub video_sample_count: usize,
    pub audio_trims_start: AudioTrimMap,
    pub audio_trims_end: AudioTrimMap,
}

/// Resultado do planejamento de corte (`PlanExport`) com ajuste exato ao IDR anterior ou igual.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemuxPlanSummary {
    pub mode: ExportMode,
    pub strategy: MultiRunStrategy,
    pub requested_in_ms: u64,
    pub requested_out_ms: u64,
    pub actual_in_ms: u64,
    pub actual_out_ms: u64,
    pub compacted_pause_ms: u64,
    pub effective_duration_ms: u64,
    pub runs: Vec<PlannedRunSlice>,
    pub pinned_segment_ids: Vec<i64>,
    pub estimated_output_bytes: u64,
    pub requires_multi_run_confirmation: bool,
}

/// Plano interno completo pronto para execução em streaming (sem nova leitura de `trun`).
#[derive(Debug, Clone)]
pub struct PreparedRemuxPlan {
    pub summary: RemuxPlanSummary,
    pub init_path: PathBuf,
    pub sources: Vec<RemuxSourceFragment>,
    run_tracks: Vec<PlannedRunTracks>,
}

#[derive(Debug, Clone)]
struct PlannedRunTracks {
    run_no: u32,
    video_start_90k: u64,
    video_end_90k: u64,
    video_samples: Vec<IndexedTrackSample>,
    /// Mapa `source_track_id (2..=5) -> amostras selecionadas + trims inicial/final do run`.
    audio_tracks: BTreeMap<u32, PlannedRunAudioTrack>,
}

#[derive(Debug, Clone)]
struct PlannedRunAudioTrack {
    samples: Vec<IndexedTrackSample>,
    trim_start_samples: u32,
    trim_end_samples: u32,
}

/// Resultado de um arquivo MP4 exportado e validado no disco.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedMp4Artifact {
    pub path: PathBuf,
    pub run_nos: Vec<u32>,
    pub size_bytes: u64,
    pub sha256_hex: String,
    pub track_ids: Vec<u32>,
    pub video_sample_count: u32,
    pub audio_sample_counts: Vec<(u32, u32)>,
    pub uses_mdat_largesize: bool,
}

/// Relatório completo de execução do remux (1 arquivo em `CompactWithElst`, ou 1 por `run_no` em
/// `SplitByRunNo`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemuxOutputReport {
    pub mode: ExportMode,
    pub strategy: MultiRunStrategy,
    pub actual_in_ms: u64,
    pub actual_out_ms: u64,
    pub files: Vec<ExportedMp4Artifact>,
    pub encoder_calls: u32,
}

/// Layout 64-bit verificável de `moov` + `mdat` + `co64` (permite testar offsets > 4 GiB sem
/// gravar 4 GiB em disco nos testes unitários).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdatLayout64 {
    pub mdat_offset: u64,
    pub mdat_header_len: u64,
    pub mdat_total_size: u64,
    pub uses_largesize: bool,
    pub chunk_offsets: Vec<u64>,
}

/// Calcula o layout 64-bit (`co64` + `mdat` normal ou `largesize`) com aritmética verificada.
pub fn compute_co64_and_mdat_layout(
    ftyp_len: u64,
    moov_len: u64,
    chunk_sizes: &[u64],
) -> Result<MdatLayout64, RemuxError> {
    let mdat_offset = ftyp_len.checked_add(moov_len).ok_or(RemuxError::Overflow)?;
    let mut payload_total: u64 = 0;
    for &sz in chunk_sizes {
        payload_total = payload_total.checked_add(sz).ok_or(RemuxError::Overflow)?;
    }

    let uses_largesize =
        payload_total.checked_add(8).ok_or(RemuxError::Overflow)? > u64::from(u32::MAX);
    let mdat_header_len: u64 = if uses_largesize { 16 } else { 8 };
    let mdat_total_size = mdat_header_len
        .checked_add(payload_total)
        .ok_or(RemuxError::Overflow)?;

    let data_base = mdat_offset
        .checked_add(mdat_header_len)
        .ok_or(RemuxError::Overflow)?;
    let mut chunk_offsets = Vec::with_capacity(chunk_sizes.len());
    let mut cursor = data_base;
    for &sz in chunk_sizes {
        chunk_offsets.push(cursor);
        cursor = cursor.checked_add(sz).ok_or(RemuxError::Overflow)?;
    }

    Ok(MdatLayout64 {
        mdat_offset,
        mdat_header_len,
        mdat_total_size,
        uses_largesize,
        chunk_offsets,
    })
}

/// Lê e indexa `moof`/`trun`/`mdat`/`uuid` de um arquivo `.m4s` em disco sem reter payloads em RAM.
pub fn read_fragment_sample_index(
    path: &Path,
    source_index: usize,
) -> Result<IndexedFragment, RemuxError> {
    let bytes = fs::read(path)?;
    // Valida integridade estrutural, limites mdat e SHA-256 da caixa uuid.
    let verified = parse_and_verify_fragment_m4s(&bytes)?;

    let mut moof_start: usize = 0;
    let mut moof_body: Option<&[u8]> = None;
    let mut mdat_data_start: usize = 0;
    let mut mdat_data_end: usize = 0;

    let mut offset = 0usize;
    while offset < bytes.len() {
        let slice = &bytes[offset..];
        let mut cursor = Cursor::new(slice);
        let header = Header::read_from(&mut cursor)
            .map_err(|e| MediaError::Mp4Atom(format!("Header em .m4s: {e}")))?;
        let header_len = cursor.position() as usize;
        let body_len = header
            .size
            .ok_or_else(|| MediaError::InvalidBox("caixa sem tamanho em .m4s".to_string()))?;
        let box_len = header_len
            .checked_add(body_len)
            .ok_or(RemuxError::Overflow)?;
        if offset + box_len > bytes.len() {
            return Err(MediaError::InvalidFragment("caixa truncada em .m4s".to_string()).into());
        }

        if header.kind == FourCC::new(b"moof") {
            moof_start = offset;
            moof_body = Some(&bytes[offset + header_len..offset + box_len]);
        } else if header.kind == FourCC::new(b"mdat") {
            mdat_data_start = offset + header_len;
            mdat_data_end = offset + box_len;
        }
        offset += box_len;
    }

    let moof_body = moof_body
        .ok_or_else(|| MediaError::InvalidFragment("fragmento sem caixa moof".to_string()))?;

    let mut tracks = BTreeMap::new();
    let mut pos = 0usize;
    while pos < moof_body.len() {
        let (tag, body, next_pos) = read_child_box(moof_body, pos)?;
        pos = next_pos;
        if tag == *b"traf" {
            let indexed = parse_traf_samples(
                body,
                source_index,
                moof_start,
                mdat_data_start,
                mdat_data_end,
            )?;
            tracks.insert(indexed.track_id, indexed);
        }
    }

    Ok(IndexedFragment {
        source_index,
        sequence_number: verified.sequence_number,
        metadata: verified.metadata,
        tracks,
    })
}

/// Extrai os descritores de trilha (`stsd`, dimensões, timescale, handler) de `init.mp4`.
pub fn parse_init_track_descriptors(
    init_bytes: &[u8],
) -> Result<BTreeMap<u32, InitTrackDescriptor>, RemuxError> {
    let _ = validate_init_segment(init_bytes)?;
    let mut moov_body: Option<&[u8]> = None;

    let mut offset = 0usize;
    while offset < init_bytes.len() {
        let (tag, body, next_pos) = read_child_box(init_bytes, offset)?;
        offset = next_pos;
        if tag == *b"moov" {
            moov_body = Some(body);
            break;
        }
    }
    let moov_body =
        moov_body.ok_or_else(|| MediaError::InvalidBox("init.mp4 sem caixa moov".to_string()))?;

    let mut descriptors = BTreeMap::new();
    let mut pos = 0usize;
    while pos < moov_body.len() {
        let (tag, body, next_pos) = read_child_box(moov_body, pos)?;
        pos = next_pos;
        if tag == *b"trak" {
            let desc = parse_init_trak_descriptor(body)?;
            descriptors.insert(desc.track_id, desc);
        }
    }

    Ok(descriptors)
}

/// Margem segura de pré-roll (20 s, cobrindo 3–4+ segmentos de ~5 s) para a busca do
/// keyframe IDR anterior sem precisar abrir todos os `.m4s` de uma sessão longa.
pub const REMUX_PLAN_PREROLL_MS: u64 = 20_000;
/// Margem pós-roll (5 s) após `requested_out_ms` para cobrir amostras de borda direita/áudio.
pub const REMUX_PLAN_POSTROLL_MS: u64 = 5_000;

/// Pré-filtra os fragmentos `.m4s` candidatos antes de abrir cabeçalhos no disco:
/// mantém todos os fragmentos que intersectam `[requested_in_ms - 20s, requested_out_ms + 5s]`
/// e garante também o último fragmento imediatamente anterior a `requested_in_ms` em cada `run_no`
/// presente na janela. Caso o filtro fique vazio (ex.: metadados com timestamps sintéticos),
/// retorna todos os fragmentos ordenados como fallback seguro.
pub fn select_remux_candidate_sources(
    sources: &[RemuxSourceFragment],
    requested_in_ms: u64,
    requested_out_ms: u64,
) -> Vec<RemuxSourceFragment> {
    let mut ordered = sources.to_vec();
    ordered.sort_by_key(|s| (s.run_no, s.seq, s.start_ms));
    if ordered.is_empty() {
        return ordered;
    }

    let window_start = requested_in_ms.saturating_sub(REMUX_PLAN_PREROLL_MS);
    let window_end = requested_out_ms.saturating_add(REMUX_PLAN_POSTROLL_MS);

    let mut include_indices = std::collections::BTreeSet::new();
    let mut prev_before_in_by_run: BTreeMap<u32, usize> = BTreeMap::new();
    let mut runs_in_window = std::collections::BTreeSet::new();

    for (idx, src) in ordered.iter().enumerate() {
        if src.end_ms <= requested_in_ms {
            prev_before_in_by_run.insert(src.run_no, idx);
        }
        if src.end_ms >= window_start && src.start_ms <= window_end {
            include_indices.insert(idx);
            runs_in_window.insert(src.run_no);
        }
    }

    for run_no in runs_in_window {
        if let Some(&prev_idx) = prev_before_in_by_run.get(&run_no) {
            include_indices.insert(prev_idx);
        }
    }

    if include_indices.is_empty() {
        return ordered;
    }

    include_indices
        .into_iter()
        .map(|idx| ordered[idx].clone())
        .collect()
}

/// Calcula o plano de remux ajustando o início ao **keyframe IDR anterior ou igual**, selecionando
/// unidades AAC inteiras que intersectam o intervalo efetivo e determinando os pins necessários
/// (inclusive vizinhos de áudio e IDR).
pub fn plan_remux_selection(
    init_path: &Path,
    sources: &[RemuxSourceFragment],
    requested_in_ms: u64,
    requested_out_ms: u64,
    mode: ExportMode,
    strategy: MultiRunStrategy,
) -> Result<PreparedRemuxPlan, RemuxError> {
    if requested_out_ms <= requested_in_ms {
        return Err(RemuxError::InvalidRange(format!(
            "out_ms ({requested_out_ms}) deve ser maior que in_ms ({requested_in_ms})"
        )));
    }
    if sources.is_empty() {
        return Err(RemuxError::Expired(
            "nenhum fragmento disponível na sessão para o intervalo pedido".to_string(),
        ));
    }

    let sorted_sources = select_remux_candidate_sources(sources, requested_in_ms, requested_out_ms);

    // Indexa apenas os fragmentos candidatos (lê apenas headers moof/trun/uuid).
    let mut indexed_list = Vec::with_capacity(sorted_sources.len());
    for (idx, src) in sorted_sources.iter().enumerate() {
        indexed_list.push(read_fragment_sample_index(&src.path, idx)?);
    }

    let req_in_90k = ms_to_90k(requested_in_ms);
    let req_out_90k = ms_to_90k(requested_out_ms);

    // Agrupa fragmentos por `run_no` em ordem cronológica.
    let mut runs_map: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (idx, src) in sorted_sources.iter().enumerate() {
        runs_map.entry(src.run_no).or_default().push(idx);
    }

    let audio_source_ids: &[u32] = match mode {
        ExportMode::Mixed => &[TRACK_ID_MIX_AUDIO],
        ExportMode::Editing => &[
            TRACK_ID_GAME_AUDIO,
            TRACK_ID_DISCORD_AUDIO,
            TRACK_ID_MIC_AUDIO,
        ],
    };

    let mut planned_runs = Vec::new();
    let mut planned_summaries = Vec::new();
    let mut pinned_ids_set = std::collections::BTreeSet::new();

    for (run_no, frag_indices) in runs_map {
        // Coleta todas as amostras de vídeo deste run em ordem.
        let mut run_video: Vec<IndexedTrackSample> = Vec::new();
        for &fidx in &frag_indices {
            if let Some(vt) = indexed_list[fidx].tracks.get(&TRACK_ID_VIDEO) {
                run_video.extend_from_slice(&vt.samples);
            }
        }
        if run_video.is_empty() {
            continue;
        }

        let run_start_90k = run_video[0].pts_track;
        let run_end_90k = run_video
            .last()
            .map(|s| s.pts_track.saturating_add(u64::from(s.duration)))
            .unwrap_or(run_start_90k);

        // Verifica se o run intersecta [req_in_90k, req_out_90k).
        if run_end_90k <= req_in_90k || run_start_90k >= req_out_90k {
            continue;
        }

        // Se o trecho inicial pedido antecede o primeiro segmento disponível e já houve evicção
        // (`seq > 1`), o keyframe IDR de abertura expirou no anel (seção 8.1).
        if planned_runs.is_empty() && req_in_90k < run_start_90k {
            let first_frag = &sorted_sources[frag_indices[0]];
            if first_frag.seq > 1 {
                return Err(RemuxError::Expired(format!(
                    "primeiro IDR anterior ou igual a {requested_in_ms} ms já expirou (primeiro segmento disponível seq={} começa em {} ms)",
                    first_frag.seq,
                    pts_90k_to_ms(run_start_90k)
                )));
            }
        }

        let target_in_90k = req_in_90k.max(run_start_90k);
        let target_out_90k = req_out_90k.min(run_end_90k);

        // Ajusta início ao IDR anterior ou igual a `target_in_90k` dentro deste run (seção 8.1).
        let Some(idr_pos) = run_video
            .iter()
            .rposition(|s| s.is_sync && s.pts_track <= target_in_90k)
        else {
            return Err(RemuxError::Expired(format!(
                "primeiro IDR anterior ou igual a {} ms expirou no run {run_no}",
                pts_90k_to_ms(target_in_90k)
            )));
        };

        // Ajusta fim à fronteira de amostra de vídeo que cobre `target_out_90k`.
        let mut end_idx_exclusive = idr_pos + 1;
        while end_idx_exclusive < run_video.len() {
            let prev = &run_video[end_idx_exclusive - 1];
            let prev_end = prev.pts_track.saturating_add(u64::from(prev.duration));
            if prev_end >= target_out_90k {
                break;
            }
            end_idx_exclusive += 1;
        }

        let selected_video = run_video[idr_pos..end_idx_exclusive].to_vec();
        let actual_in_90k = selected_video[0].pts_track;
        let actual_out_90k = selected_video
            .last()
            .map(|s| s.pts_track.saturating_add(u64::from(s.duration)))
            .unwrap_or(actual_in_90k);

        for s in &selected_video {
            if let Some(seg_id) = sorted_sources[s.source_index].segment_id {
                pinned_ids_set.insert(seg_id);
            }
        }

        // Seleciona todas as unidades AAC inteiras que intersectam [actual_in_48k, actual_out_48k).
        let actual_in_48k = pts_90k_to_48k(actual_in_90k);
        let actual_out_48k = pts_90k_to_48k(actual_out_90k);

        let first_run_frag_idx = frag_indices[0];
        let last_run_frag_idx = *frag_indices.last().unwrap();
        let first_run_trims = sorted_sources[first_run_frag_idx].audio_trims;
        let last_run_trims = sorted_sources[last_run_frag_idx].audio_trims;
        let run_break_reason = sorted_sources[first_run_frag_idx].break_reason;

        let mut run_audio_tracks = BTreeMap::new();
        let mut eff_trims_start = AudioTrimMap::default();
        let mut eff_trims_end = AudioTrimMap::default();

        for &tid in audio_source_ids {
            let mut all_audio: Vec<IndexedTrackSample> = Vec::new();
            for &fidx in &frag_indices {
                if let Some(at) = indexed_list[fidx].tracks.get(&tid) {
                    all_audio.extend_from_slice(&at.samples);
                }
            }

            let selected_audio: Vec<IndexedTrackSample> = all_audio
                .into_iter()
                .filter(|s| {
                    let s_end = s.pts_track.saturating_add(u64::from(s.duration));
                    s.pts_track < actual_out_48k && s_end > actual_in_48k
                })
                .collect();

            for s in &selected_audio {
                if let Some(seg_id) = sorted_sources[s.source_index].segment_id {
                    pinned_ids_set.insert(seg_id);
                }
            }

            // Aplica start_samples apenas se a 1ª amostra selecionada pertence ao 1º fragmento do run.
            let trim_start = if selected_audio
                .first()
                .map(|s| s.source_index == first_run_frag_idx)
                .unwrap_or(false)
            {
                track_trim_for_id(&first_run_trims, tid).start_samples
            } else {
                0
            };
            // Aplica end_samples apenas se a última amostra selecionada pertence ao último fragmento do run.
            let trim_end = if selected_audio
                .last()
                .map(|s| s.source_index == last_run_frag_idx)
                .unwrap_or(false)
            {
                track_trim_for_id(&last_run_trims, tid).end_samples
            } else {
                0
            };

            set_track_trim_for_id(
                &mut eff_trims_start,
                tid,
                TrackAudioTrim {
                    start_samples: trim_start,
                    end_samples: 0,
                },
            );
            set_track_trim_for_id(
                &mut eff_trims_end,
                tid,
                TrackAudioTrim {
                    start_samples: 0,
                    end_samples: trim_end,
                },
            );

            run_audio_tracks.insert(
                tid,
                PlannedRunAudioTrack {
                    samples: selected_audio,
                    trim_start_samples: trim_start,
                    trim_end_samples: trim_end,
                },
            );
        }

        planned_summaries.push(PlannedRunSlice {
            run_no,
            break_reason: run_break_reason,
            actual_in_90k,
            actual_out_90k,
            actual_in_ms: pts_90k_to_ms(actual_in_90k),
            actual_out_ms: pts_90k_to_ms(actual_out_90k),
            duration_90k: actual_out_90k.saturating_sub(actual_in_90k),
            video_sample_count: selected_video.len(),
            audio_trims_start: eff_trims_start,
            audio_trims_end: eff_trims_end,
        });

        planned_runs.push(PlannedRunTracks {
            run_no,
            video_start_90k: actual_in_90k,
            video_end_90k: actual_out_90k,
            video_samples: selected_video,
            audio_tracks: run_audio_tracks,
        });
    }

    if planned_runs.is_empty() {
        return Err(RemuxError::Expired(
            "nenhuma amostra de vídeo cobre o intervalo solicitado".to_string(),
        ));
    }

    // Regra seção 8.1: em modo CompactWithElst, múltiplos runs só podem ser unidos se todas as
    // descontinuidades posteriores forem pausas deliberadas (`BreakReason::Focus`).
    if planned_runs.len() > 1 && strategy == MultiRunStrategy::CompactWithElst {
        for slice in planned_summaries.iter().skip(1) {
            if slice.break_reason != BreakReason::Focus {
                return Err(RemuxError::IncompatibleMultiRun(format!(
                    "run {} possui break_reason={:?} (não é pausa deliberada); use MultiRunStrategy::SplitByRunNo",
                    slice.run_no, slice.break_reason
                )));
            }
        }
    }

    let actual_in_ms = planned_summaries.first().unwrap().actual_in_ms;
    let actual_out_ms = planned_summaries.last().unwrap().actual_out_ms;
    let effective_duration_90k: u64 = planned_summaries.iter().map(|r| r.duration_90k).sum();
    let effective_duration_ms = pts_90k_to_ms(effective_duration_90k);
    let span_ms = actual_out_ms.saturating_sub(actual_in_ms);
    let compacted_pause_ms = span_ms.saturating_sub(effective_duration_ms);

    let mut payload_bytes: u64 = 0;
    for r in &planned_runs {
        for s in &r.video_samples {
            payload_bytes = payload_bytes.saturating_add(u64::from(s.size));
        }
        for at in r.audio_tracks.values() {
            for s in &at.samples {
                payload_bytes = payload_bytes.saturating_add(u64::from(s.size));
            }
        }
    }
    // Margem conservadora de contêiner (ftyp + moov + tabelas stsz/co64/elst).
    let estimated_output_bytes = payload_bytes.saturating_add(64 * 1024);

    let summary = RemuxPlanSummary {
        mode,
        strategy,
        requested_in_ms,
        requested_out_ms,
        actual_in_ms,
        actual_out_ms,
        compacted_pause_ms,
        effective_duration_ms,
        requires_multi_run_confirmation: planned_summaries.len() > 1,
        runs: planned_summaries,
        pinned_segment_ids: pinned_ids_set.into_iter().collect(),
        estimated_output_bytes,
    };

    Ok(PreparedRemuxPlan {
        summary,
        init_path: init_path.to_path_buf(),
        sources: sorted_sources,
        run_tracks: planned_runs,
    })
}

/// Executa o remux sem recodificação gerando um MP4 fast-start (`ftyp` + `moov` + `mdat`) em
/// streaming (blocos `<= 1 MiB`), sem caixa privada `uuid`, com `co64` e `edts/elst` v1.
///
/// - Em `MultiRunStrategy::CompactWithElst`: produz 1 arquivo MP4 em `output_path`.
/// - Em `MultiRunStrategy::SplitByRunNo`: produz 1 arquivo MP4 por `run_no` (quando houver >1 run,
///   usa sufixo `_part01.mp4`, `_part02.mp4`, etc., nunca sobrescrevendo destinos existentes).
pub fn execute_remux_plan(
    plan: &PreparedRemuxPlan,
    output_path: &Path,
    cancel_flag: Option<&AtomicBool>,
) -> Result<RemuxOutputReport, RemuxError> {
    execute_with_progress(plan, output_path, cancel_flag, &mut |_| {})
}

pub(crate) fn execute_with_progress(
    plan: &PreparedRemuxPlan,
    output_path: &Path,
    cancel_flag: Option<&AtomicBool>,
    progress: &mut dyn FnMut(usize),
) -> Result<RemuxOutputReport, RemuxError> {
    let init_bytes = fs::read(&plan.init_path)?;
    let init_tracks = parse_init_track_descriptors(&init_bytes)?;

    let mut files = Vec::new();
    match plan.summary.strategy {
        MultiRunStrategy::CompactWithElst => {
            let artifact = write_single_fast_start_mp4(
                &init_tracks,
                &plan.sources,
                &plan.run_tracks,
                plan.summary.mode,
                output_path,
                cancel_flag,
                progress,
            )?;
            files.push(artifact);
        }
        MultiRunStrategy::SplitByRunNo => {
            if plan.run_tracks.len() == 1 {
                let artifact = write_single_fast_start_mp4(
                    &init_tracks,
                    &plan.sources,
                    &plan.run_tracks,
                    plan.summary.mode,
                    output_path,
                    cancel_flag,
                    progress,
                )?;
                files.push(artifact);
            } else {
                for (part_idx, run) in plan.run_tracks.iter().enumerate() {
                    if is_cancelled(cancel_flag) {
                        for done in &files {
                            let _ = fs::remove_file(&done.path);
                        }
                        return Err(RemuxError::Cancelled);
                    }
                    let part_path = derive_split_part_path(output_path, part_idx + 1);
                    match write_single_fast_start_mp4(
                        &init_tracks,
                        &plan.sources,
                        std::slice::from_ref(run),
                        plan.summary.mode,
                        &part_path,
                        cancel_flag,
                        progress,
                    ) {
                        Ok(artifact) => files.push(artifact),
                        Err(err) => {
                            // Remove qualquer parte já gravada nesta operação para não deixar `_part01` órfão.
                            for done in &files {
                                let _ = fs::remove_file(&done.path);
                            }
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    Ok(RemuxOutputReport {
        mode: plan.summary.mode,
        strategy: plan.summary.strategy,
        actual_in_ms: plan.summary.actual_in_ms,
        actual_out_ms: plan.summary.actual_out_ms,
        files,
        // Garantia verificável (seção 8.1): zero chamadas a qualquer encoder.
        encoder_calls: 0,
    })
}

/// Deriva o caminho determinístico para o fallback dividido por `run_no` (`clip.mp4` -> `clip_part01.mp4`).
pub fn derive_split_part_path(base_output: &Path, part_index_1based: usize) -> PathBuf {
    let stem = base_output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let ext = base_output
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4");
    base_output.with_file_name(format!("{stem}_part{part_index_1based:02}.{ext}"))
}

const WINDOWS_RESERVED_FILENAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Higieniza o nome do jogo para uso seguro em nomes de arquivo no Windows:
/// remove `\ / : * ? " < > |`, caracteres de controle, espaços duplicados, pontos/espaços no fim
/// e nomes reservados (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`). Fallback: `"Clipe"`.
pub fn sanitize_export_game_name(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut prev_space = false;

    for ch in raw.chars() {
        let invalid = matches!(
            ch,
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
        ) || ch.is_control();
        if invalid || ch.is_whitespace() {
            if !prev_space && !cleaned.is_empty() {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }

    let trimmed = cleaned.trim_matches(|c: char| c == ' ' || c == '.');
    let mut truncated: String = trimmed.chars().take(64).collect();
    truncated = truncated
        .trim_matches(|c: char| c == ' ' || c == '.')
        .to_string();

    if truncated.is_empty() {
        return "Clipe".to_string();
    }

    let base_token = truncated
        .split('.')
        .next()
        .unwrap_or(&truncated)
        .trim()
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_FILENAMES.contains(&base_token.as_str()) {
        return format!("{truncated}_Clipe");
    }

    truncated
}

/// Formata componentes de data/hora local no padrão `YYYY-MM-DD_HH-mm-ss`.
pub fn format_export_timestamp_parts(
    year: u16,
    month: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
) -> String {
    format!("{year:04}-{month:02}-{day:02}_{hour:02}-{minute:02}-{second:02}")
}

/// Retorna a data/hora local atual formatada como `YYYY-MM-DD_HH-mm-ss`
/// (via Win32 `GetLocalTime` no Windows; fallback UTC em outros sistemas).
pub fn format_local_timestamp_for_filename() -> String {
    #[cfg(windows)]
    {
        let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format_export_timestamp_parts(
            st.wYear,
            st.wMonth,
            st.wDay,
            st.wHour,
            st.wMinute,
            st.wSecond,
        )
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let (year, month, day, hour, minute, second) = unix_secs_to_utc_parts(secs);
        format_export_timestamp_parts(year, month, day, hour, minute, second)
    }
}

#[cfg(not(windows))]
fn unix_secs_to_utc_parts(secs: i64) -> (u16, u16, u16, u16, u16, u16) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = (rem / 3600) as u16;
    let minute = ((rem % 3600) / 60) as u16;
    let second = (rem % 60) as u16;

    // Algoritmo civil_from_days (Howard Hinnant).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + if m <= 2 { 1 } else { 0 }).max(1970) as u16;
    (year, m as u16, d as u16, hour, minute, second)
}

/// Gera o caminho legível e único `<NomeDoJogo>_<YYYY-MM-DD>_<HH-mm-ss>[_edicao][_N].mp4`
/// evitando colisões tanto com `<base>.mp4` quanto com `<base>_part01.mp4`.
pub fn build_unique_export_path(
    export_root: &Path,
    game_name: &str,
    mode: ExportMode,
    timestamp: &str,
) -> PathBuf {
    let clean_game = sanitize_export_game_name(game_name);
    let mode_suffix = match mode {
        ExportMode::Mixed => "",
        ExportMode::Editing => "_edicao",
    };
    let stem = format!("{clean_game}_{timestamp}{mode_suffix}");

    let first = export_root.join(format!("{stem}.mp4"));
    if !first.exists() && !derive_split_part_path(&first, 1).exists() {
        return first;
    }

    for counter in 2u32..10_000 {
        let candidate = export_root.join(format!("{stem}_{counter}.mp4"));
        if !candidate.exists() && !derive_split_part_path(&candidate, 1).exists() {
            return candidate;
        }
    }

    export_root.join(format!("{stem}_extra.mp4"))
}

#[derive(Debug, Clone)]
struct ElstEntryV1 {
    segment_duration: u64,
    media_time: i64,
}

#[derive(Debug, Clone)]
struct TrackExportPlan {
    out_track_id: u32,
    is_video: bool,
    timescale: u32,
    handler_type: [u8; 4],
    handler_name: String,
    width: u32,
    height: u32,
    stsd_box: Vec<u8>,
    samples: Vec<IndexedTrackSample>,
    media_duration: u64,
    edits: Vec<ElstEntryV1>,
}

#[derive(Debug, Clone)]
struct InterleavedChunk {
    track_idx: usize,
    sample_range: std::ops::Range<usize>,
    total_bytes: u64,
}

fn write_single_fast_start_mp4(
    init_tracks: &BTreeMap<u32, InitTrackDescriptor>,
    sources: &[RemuxSourceFragment],
    runs: &[PlannedRunTracks],
    mode: ExportMode,
    output_path: &Path,
    cancel_flag: Option<&AtomicBool>,
    progress: &mut dyn FnMut(usize),
) -> Result<ExportedMp4Artifact, RemuxError> {
    if is_cancelled(cancel_flag) {
        return Err(RemuxError::Cancelled);
    }
    if output_path.exists() {
        return Err(RemuxError::OutputAlreadyExists(
            output_path.display().to_string(),
        ));
    }
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }

    // 1) Monta lista de trilhas de saída conforme o modo (Mixado: 1 + 5; Edição: 1 + 2,3,4).
    let selected_source_tracks: Vec<(u32, &str)> = match mode {
        ExportMode::Mixed => vec![(TRACK_ID_VIDEO, "Video"), (TRACK_ID_MIX_AUDIO, "Mix")],
        ExportMode::Editing => vec![
            (TRACK_ID_VIDEO, "Video"),
            (TRACK_ID_GAME_AUDIO, "Jogo"),
            (TRACK_ID_DISCORD_AUDIO, "Discord"),
            (TRACK_ID_MIC_AUDIO, "Microfone"),
        ],
    };

    let mut export_tracks: Vec<TrackExportPlan> = Vec::with_capacity(selected_source_tracks.len());
    let mut movie_duration_90k: u64 = 0;
    for r in runs {
        movie_duration_90k = movie_duration_90k
            .checked_add(r.video_end_90k.saturating_sub(r.video_start_90k))
            .ok_or(RemuxError::Overflow)?;
    }

    for (idx, &(src_tid, label)) in selected_source_tracks.iter().enumerate() {
        let out_tid = (idx + 1) as u32;
        let desc = init_tracks.get(&src_tid).ok_or_else(|| {
            MediaError::InvalidBox(format!("init.mp4 não possui trilha {src_tid}"))
        })?;

        let mut samples = Vec::new();
        let mut edits = Vec::new();
        let mut cum_media_time: u64 = 0;

        if desc.is_video {
            for r in runs {
                let run_dur_90k = r.video_end_90k.saturating_sub(r.video_start_90k);
                let run_media_dur: u64 =
                    r.video_samples.iter().map(|s| u64::from(s.duration)).sum();
                if run_dur_90k > 0 && run_media_dur > 0 {
                    edits.push(ElstEntryV1 {
                        segment_duration: run_dur_90k,
                        media_time: cum_media_time as i64,
                    });
                }
                samples.extend_from_slice(&r.video_samples);
                cum_media_time = cum_media_time
                    .checked_add(run_media_dur)
                    .ok_or(RemuxError::Overflow)?;
            }
        } else {
            for r in runs {
                let run_dur_90k = r.video_end_90k.saturating_sub(r.video_start_90k);
                let run_start_48k = pts_90k_to_48k(r.video_start_90k);
                let audio = r.audio_tracks.get(&src_tid);

                let Some(audio) = audio else {
                    if run_dur_90k > 0 {
                        edits.push(ElstEntryV1 {
                            segment_duration: run_dur_90k,
                            media_time: -1,
                        });
                    }
                    continue;
                };

                if audio.samples.is_empty() {
                    if run_dur_90k > 0 {
                        edits.push(ElstEntryV1 {
                            segment_duration: run_dur_90k,
                            media_time: -1,
                        });
                    }
                    continue;
                }

                let first_pts_48k = audio.samples[0].pts_track;
                let run_media_dur_48k: u64 =
                    audio.samples.iter().map(|s| u64::from(s.duration)).sum();

                let mut active_movie_dur_90k = run_dur_90k;
                let lead_offset_48k: u64;

                if first_pts_48k > run_start_48k {
                    // Áudio começa após o vídeo: insere empty edit `-1` pelo intervalo vazio real.
                    let gap_48k = first_pts_48k - run_start_48k;
                    let gap_90k = pts_48k_to_90k(gap_48k).min(run_dur_90k);
                    if gap_90k > 0 {
                        edits.push(ElstEntryV1 {
                            segment_duration: gap_90k,
                            media_time: -1,
                        });
                        active_movie_dur_90k = run_dur_90k.saturating_sub(gap_90k);
                    }
                    lead_offset_48k = u64::from(audio.trim_start_samples);
                } else {
                    lead_offset_48k = (run_start_48k - first_pts_48k)
                        .saturating_add(u64::from(audio.trim_start_samples));
                }

                let safe_lead = lead_offset_48k.min(run_media_dur_48k.saturating_sub(1));
                let usable_48k = run_media_dur_48k
                    .saturating_sub(safe_lead)
                    .saturating_sub(u64::from(audio.trim_end_samples));
                let usable_90k = pts_48k_to_90k(usable_48k);
                let seg_dur_90k = active_movie_dur_90k.min(usable_90k).max(1);

                edits.push(ElstEntryV1 {
                    segment_duration: seg_dur_90k,
                    media_time: (cum_media_time.saturating_add(safe_lead)) as i64,
                });
                if seg_dur_90k < active_movie_dur_90k {
                    edits.push(ElstEntryV1 {
                        segment_duration: active_movie_dur_90k - seg_dur_90k,
                        media_time: -1,
                    });
                }

                samples.extend_from_slice(&audio.samples);
                cum_media_time = cum_media_time
                    .checked_add(run_media_dur_48k)
                    .ok_or(RemuxError::Overflow)?;
            }
        }

        export_tracks.push(TrackExportPlan {
            out_track_id: out_tid,
            is_video: desc.is_video,
            timescale: desc.timescale,
            handler_type: desc.handler_type,
            handler_name: label.to_string(),
            width: desc.width,
            height: desc.height,
            stsd_box: desc.stsd_box.clone(),
            samples,
            media_duration: cum_media_time,
            edits,
        });
    }

    // 2) Intercala chunks (~0,5 s por chunk em cada trilha) para streaming eficiente.
    let (chunks, track_chunk_indices) = build_interleaved_chunks(&export_tracks);
    let chunk_sizes: Vec<u64> = chunks.iter().map(|c| c.total_bytes).collect();

    // 3) Passagem 1: calcula tamanho exato de `ftyp` e `moov` usando offsets `co64` (sempre 8 bytes/chunk).
    let ftyp = build_export_ftyp()?;
    let placeholder_offsets: Vec<Vec<u64>> = track_chunk_indices
        .iter()
        .map(|indices| vec![0u64; indices.len()])
        .collect();
    let moov_placeholder = build_export_moov(
        movie_duration_90k,
        &export_tracks,
        &chunks,
        &track_chunk_indices,
        &placeholder_offsets,
    )?;

    let layout = compute_co64_and_mdat_layout(
        ftyp.len() as u64,
        moov_placeholder.len() as u64,
        &chunk_sizes,
    )?;

    let mut exact_track_offsets: Vec<Vec<u64>> = Vec::with_capacity(export_tracks.len());
    for indices in &track_chunk_indices {
        let mut offs = Vec::with_capacity(indices.len());
        for &cidx in indices {
            offs.push(layout.chunk_offsets[cidx]);
        }
        exact_track_offsets.push(offs);
    }

    let moov = build_export_moov(
        movie_duration_90k,
        &export_tracks,
        &chunks,
        &track_chunk_indices,
        &exact_track_offsets,
    )?;
    if moov.len() != moov_placeholder.len() {
        return Err(RemuxError::Overflow);
    }

    // 4) Passagem 2: grava `.part` em streaming (`ftyp` + `moov` + `mdat`), com suporte a cancelamento.
    let part_path = make_part_path(output_path);
    let write_result = (|| -> Result<(u64, String), RemuxError> {
        let out_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)?;
        let mut writer = BufWriter::with_capacity(REMUX_STREAM_BUFFER_BYTES, out_file);
        let mut hasher = sha2::Sha256::new();
        use sha2::Digest as _;

        writer.write_all(&ftyp)?;
        hasher.update(&ftyp);
        writer.write_all(&moov)?;
        hasher.update(&moov);

        // Cabeçalho `mdat` (8 bytes padrão ou 16 bytes largesize > 4 GiB).
        if layout.uses_largesize {
            let mut hdr = [0u8; 16];
            hdr[0..4].copy_from_slice(&1u32.to_be_bytes());
            hdr[4..8].copy_from_slice(b"mdat");
            hdr[8..16].copy_from_slice(&layout.mdat_total_size.to_be_bytes());
            writer.write_all(&hdr)?;
            hasher.update(hdr);
        } else {
            let mut hdr = [0u8; 8];
            hdr[0..4].copy_from_slice(&(layout.mdat_total_size as u32).to_be_bytes());
            hdr[4..8].copy_from_slice(b"mdat");
            writer.write_all(&hdr)?;
            hasher.update(hdr);
        }

        // Cache leve de arquivo de origem atualmente aberto (evita reabrir a cada amostra).
        let mut open_src: Option<(usize, File)> = None;
        let mut copy_buf = vec![0u8; REMUX_STREAM_BUFFER_BYTES];

        for chunk in &chunks {
            if is_cancelled(cancel_flag) {
                return Err(RemuxError::Cancelled);
            }
            let track = &export_tracks[chunk.track_idx];
            for sample in &track.samples[chunk.sample_range.clone()] {
                if is_cancelled(cancel_flag) {
                    return Err(RemuxError::Cancelled);
                }
                let src_file = match open_src.as_mut() {
                    Some((idx, f)) if *idx == sample.source_index => f,
                    _ => {
                        let f = File::open(&sources[sample.source_index].path)?;
                        open_src = Some((sample.source_index, f));
                        &mut open_src.as_mut().unwrap().1
                    }
                };
                src_file.seek(SeekFrom::Start(sample.file_offset))?;

                let mut remaining = sample.size as usize;
                while remaining > 0 {
                    let take = remaining.min(copy_buf.len());
                    src_file.read_exact(&mut copy_buf[..take])?;
                    writer.write_all(&copy_buf[..take])?;
                    hasher.update(&copy_buf[..take]);
                    progress(take);
                    remaining -= take;
                }
            }
        }

        writer.flush()?;
        let inner_file = writer
            .into_inner()
            .map_err(|e| RemuxError::Io(e.to_string()))?;
        inner_file.sync_all()?;

        let total_size = ftyp.len() as u64 + moov.len() as u64 + layout.mdat_total_size;
        let digest = hasher.finalize();
        let checksum_hex = crate::media::bytes_to_hex(&digest);
        Ok((total_size, checksum_hex))
    })();

    let (size_bytes, checksum_hex) = match write_result {
        Ok(res) => res,
        Err(err) => {
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }
    };

    // 5) Autovalidação do `.part` gerado antes do rename atômico.
    if let Err(err) = validate_exported_mp4_file(&part_path, mode) {
        let _ = fs::remove_file(&part_path);
        return Err(err);
    }

    if output_path.exists() {
        let _ = fs::remove_file(&part_path);
        return Err(RemuxError::OutputAlreadyExists(
            output_path.display().to_string(),
        ));
    }
    fs::rename(&part_path, output_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        RemuxError::Io(e.to_string())
    })?;

    let track_ids: Vec<u32> = export_tracks.iter().map(|t| t.out_track_id).collect();
    let video_sample_count = export_tracks
        .iter()
        .find(|t| t.is_video)
        .map(|t| t.samples.len() as u32)
        .unwrap_or(0);
    let audio_sample_counts: Vec<(u32, u32)> = export_tracks
        .iter()
        .filter(|t| !t.is_video)
        .map(|t| (t.out_track_id, t.samples.len() as u32))
        .collect();
    let run_nos: Vec<u32> = runs.iter().map(|r| r.run_no).collect();

    Ok(ExportedMp4Artifact {
        path: output_path.to_path_buf(),
        run_nos,
        size_bytes,
        sha256_hex: checksum_hex,
        track_ids,
        video_sample_count,
        audio_sample_counts,
        uses_mdat_largesize: layout.uses_largesize,
    })
}

/// Resumo verificado de um MP4 convencional exportado (usado na autovalidação e nos testes B8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedExportedMp4 {
    pub top_level_boxes: Vec<[u8; 4]>,
    pub has_uuid_box: bool,
    pub moov_before_mdat: bool,
    pub movie_timescale: u32,
    pub movie_duration: u64,
    pub tracks: Vec<InspectedExportedTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedExportedTrack {
    pub track_id: u32,
    pub tkhd_flags: u32,
    pub alternate_group: i16,
    pub handler_type: [u8; 4],
    pub handler_name: String,
    pub timescale: u32,
    pub sample_count: u32,
    pub sync_sample_count: Option<u32>,
    pub uses_co64: bool,
    pub co64_entry_count: usize,
    pub elst_entry_count: usize,
    pub elst_entries: Vec<(u64, i64)>,
    pub sample_payload_sha256s: Vec<String>,
}

/// Inspeciona estruturalmente um arquivo MP4 exportado no disco, verificando caixas via `mp4-atom`,
/// ordem `ftyp -> moov -> mdat`, ausência total de `uuid`, `tkhd.flags`, `alternate_group`, `co64`,
/// `edts/elst` v1 e hashes individuais de cada amostra no `mdat`.
pub fn inspect_exported_mp4(path: &Path) -> Result<InspectedExportedMp4, RemuxError> {
    let bytes = fs::read(path)?;
    inspect_exported_mp4_bytes(&bytes)
}

pub fn inspect_exported_mp4_bytes(bytes: &[u8]) -> Result<InspectedExportedMp4, RemuxError> {
    let mut top_level_boxes = Vec::new();
    let mut has_uuid_box = false;
    let mut moov_pos: Option<usize> = None;
    let mut mdat_pos: Option<usize> = None;
    let mut moov_body: Option<&[u8]> = None;
    let mut mdat_range: Option<(u64, u64)> = None;

    let mut offset = 0usize;
    while offset < bytes.len() {
        let slice = &bytes[offset..];
        let mut cursor = Cursor::new(slice);
        let header = Header::read_from(&mut cursor)
            .map_err(|e| MediaError::Mp4Atom(format!("Header em MP4 exportado: {e}")))?;
        let header_len = cursor.position() as usize;
        let body_len = header.size.ok_or_else(|| {
            MediaError::InvalidBox("caixa sem tamanho em MP4 exportado".to_string())
        })?;
        let box_len = header_len
            .checked_add(body_len)
            .ok_or(RemuxError::Overflow)?;
        if offset + box_len > bytes.len() {
            return Err(
                MediaError::InvalidBox("caixa truncada em MP4 exportado".to_string()).into(),
            );
        }

        let tag = u32::from(header.kind).to_be_bytes();
        top_level_boxes.push(tag);
        if tag == *b"uuid" {
            has_uuid_box = true;
        } else if tag == *b"ftyp" {
            let mut s = &bytes[offset..offset + box_len];
            let _ = Any::decode(&mut s)
                .map_err(|e| MediaError::Mp4Atom(format!("ftyp decode: {e}")))?;
        } else if tag == *b"moov" {
            moov_pos = Some(offset);
            moov_body = Some(&bytes[offset + header_len..offset + box_len]);
        } else if tag == *b"mdat" {
            mdat_pos = Some(offset);
            mdat_range = Some(((offset + header_len) as u64, (offset + box_len) as u64));
        }
        offset += box_len;
    }

    let moov_before_mdat = match (moov_pos, mdat_pos) {
        (Some(m), Some(d)) => m < d,
        _ => false,
    };
    let moov_body = moov_body
        .ok_or_else(|| MediaError::InvalidBox("MP4 exportado sem caixa moov".to_string()))?;
    let (mdat_start, mdat_end) = mdat_range
        .ok_or_else(|| MediaError::InvalidBox("MP4 exportado sem caixa mdat".to_string()))?;

    let mut movie_timescale = 0u32;
    let mut movie_duration = 0u64;
    let mut tracks = Vec::new();

    let mut pos = 0usize;
    while pos < moov_body.len() {
        let (tag, body, next_pos) = read_child_box(moov_body, pos)?;
        pos = next_pos;
        if tag == *b"uuid" {
            has_uuid_box = true;
        } else if tag == *b"mvhd" && body.len() >= 28 {
            let version = body[0];
            if version == 1 && body.len() >= 32 {
                movie_timescale = read_u32_be(&body[20..24]);
                movie_duration = read_u64_be(&body[24..32]);
            } else {
                movie_timescale = read_u32_be(&body[12..16]);
                movie_duration = u64::from(read_u32_be(&body[16..20]));
            }
        } else if tag == *b"trak" {
            let (trak, found_uuid) =
                inspect_exported_trak(body, Some(bytes), mdat_start, mdat_end)?;
            if found_uuid {
                has_uuid_box = true;
            }
            tracks.push(trak);
        }
    }

    Ok(InspectedExportedMp4 {
        top_level_boxes,
        has_uuid_box,
        moov_before_mdat,
        movie_timescale,
        movie_duration,
        tracks,
    })
}

/// Autovalidação em streaming (O(tamanho do `moov`), sem carregar `mdat` em RAM — segura para >4 GiB).
fn validate_exported_mp4_file(path: &Path, mode: ExportMode) -> Result<(), RemuxError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();

    let mut pos: u64 = 0;
    let mut has_uuid_box = false;
    let mut moov_pos: Option<u64> = None;
    let mut mdat_pos: Option<u64> = None;
    let mut moov_body: Option<Vec<u8>> = None;
    let mut mdat_range: Option<(u64, u64)> = None;

    while pos < file_len {
        file.seek(SeekFrom::Start(pos))?;
        let mut hdr8 = [0u8; 8];
        file.read_exact(&mut hdr8)?;
        let size32 = read_u32_be(&hdr8[0..4]);
        let mut tag = [0u8; 4];
        tag.copy_from_slice(&hdr8[4..8]);

        let (header_len, box_size) = if size32 == 1 {
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext)?;
            let sz = read_u64_be(&ext);
            if sz < 16 {
                return Err(MediaError::InvalidBox(
                    "largesize inválido em MP4 exportado".to_string(),
                )
                .into());
            }
            (16u64, sz)
        } else if size32 == 0 {
            (8u64, file_len.saturating_sub(pos))
        } else if size32 >= 8 {
            (8u64, u64::from(size32))
        } else {
            return Err(MediaError::InvalidBox(
                "tamanho de caixa inválido em MP4 exportado".to_string(),
            )
            .into());
        };

        let box_end = pos.checked_add(box_size).ok_or(RemuxError::Overflow)?;
        if box_end > file_len {
            return Err(
                MediaError::InvalidBox("caixa truncada em MP4 exportado".to_string()).into(),
            );
        }
        let body_len = box_size - header_len;

        if tag == *b"uuid" {
            has_uuid_box = true;
        } else if tag == *b"ftyp" {
            let mut ftyp_bytes = vec![0u8; box_size as usize];
            file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut ftyp_bytes)?;
            let mut s = ftyp_bytes.as_slice();
            let _ = Any::decode(&mut s)
                .map_err(|e| MediaError::Mp4Atom(format!("ftyp decode: {e}")))?;
        } else if tag == *b"moov" {
            moov_pos = Some(pos);
            let mut body = vec![0u8; body_len as usize];
            file.read_exact(&mut body)?;
            moov_body = Some(body);
        } else if tag == *b"mdat" {
            mdat_pos = Some(pos);
            mdat_range = Some((pos + header_len, box_end));
        }
        pos = box_end;
    }

    if has_uuid_box {
        return Err(MediaError::InvalidBox(
            "MP4 exportado não pode conter caixa privada uuid".to_string(),
        )
        .into());
    }
    let moov_before_mdat = matches!((moov_pos, mdat_pos), (Some(m), Some(d)) if m < d);
    if !moov_before_mdat {
        return Err(MediaError::InvalidBox(
            "MP4 exportado deve ser fast-start (moov antes de mdat)".to_string(),
        )
        .into());
    }
    let moov_body = moov_body
        .ok_or_else(|| MediaError::InvalidBox("MP4 exportado sem caixa moov".to_string()))?;
    let (mdat_start, mdat_end) = mdat_range
        .ok_or_else(|| MediaError::InvalidBox("MP4 exportado sem caixa mdat".to_string()))?;

    let mut tracks = Vec::new();
    let mut mpos = 0usize;
    while mpos < moov_body.len() {
        let (tag, body, next_pos) = read_child_box(&moov_body, mpos)?;
        mpos = next_pos;
        if tag == *b"uuid" {
            return Err(MediaError::InvalidBox(
                "MP4 exportado não pode conter caixa privada uuid".to_string(),
            )
            .into());
        } else if tag == *b"trak" {
            let (trak, found_uuid) = inspect_exported_trak(body, None, mdat_start, mdat_end)?;
            if found_uuid {
                return Err(MediaError::InvalidBox(
                    "MP4 exportado não pode conter caixa privada uuid".to_string(),
                )
                .into());
            }
            tracks.push(trak);
        }
    }

    let expected_tracks = match mode {
        ExportMode::Mixed => 2,
        ExportMode::Editing => 4,
    };
    if tracks.len() != expected_tracks {
        return Err(MediaError::InvalidBox(format!(
            "contagem de trilhas inesperada no MP4 exportado ({}, esperado {expected_tracks})",
            tracks.len()
        ))
        .into());
    }
    for trk in &tracks {
        if trk.tkhd_flags != EXPORT_TKHD_FLAGS || trk.alternate_group != EXPORT_ALTERNATE_GROUP {
            return Err(MediaError::InvalidBox(format!(
                "tkhd inválido na trilha {}: flags=0x{:06X}, alternate_group={}",
                trk.track_id, trk.tkhd_flags, trk.alternate_group
            ))
            .into());
        }
        if !trk.uses_co64 {
            return Err(MediaError::InvalidBox(format!(
                "trilha {} deve usar co64 (64-bit offsets)",
                trk.track_id
            ))
            .into());
        }
    }
    Ok(())
}

fn inspect_exported_trak(
    trak_body: &[u8],
    full_file: Option<&[u8]>,
    mdat_start: u64,
    mdat_end: u64,
) -> Result<(InspectedExportedTrack, bool), RemuxError> {
    let mut track_id = 0u32;
    let mut tkhd_flags = 0u32;
    let mut alternate_group = 0i16;
    let mut handler_type = [0u8; 4];
    let mut handler_name = String::new();
    let mut timescale = 0u32;
    let mut sample_sizes = Vec::new();
    let mut sync_sample_count = None;
    let mut stsc_entries: Vec<(u32, u32)> = Vec::new();
    let mut co64_offsets: Vec<u64> = Vec::new();
    let mut uses_co64 = false;
    let mut elst_entries: Vec<(u64, i64)> = Vec::new();
    let mut found_uuid = false;

    let mut pos = 0usize;
    while pos < trak_body.len() {
        let (tag, body, next_pos) = read_child_box(trak_body, pos)?;
        let raw_box = &trak_body[pos..next_pos];
        pos = next_pos;
        if tag == *b"uuid" {
            found_uuid = true;
        } else if tag == *b"tkhd" && body.len() >= 40 {
            let version = body[0];
            tkhd_flags = u32::from_be_bytes([0, body[1], body[2], body[3]]);
            if version == 1 && body.len() >= 48 {
                track_id = read_u32_be(&body[20..24]);
                alternate_group = i16::from_be_bytes([body[46], body[47]]);
            } else {
                track_id = read_u32_be(&body[12..16]);
                alternate_group = i16::from_be_bytes([body[34], body[35]]);
            }
        } else if tag == *b"edts" {
            let mut s = raw_box;
            let edts = Edts::decode(&mut s)
                .map_err(|e| MediaError::Mp4Atom(format!("Edts::decode em MP4 exportado: {e}")))?;
            if let Some(elst) = edts.elst {
                for entry in elst.entries {
                    let media_time = entry.media_time.map(|v| v as i64).unwrap_or(-1);
                    elst_entries.push((entry.segment_duration, media_time));
                }
            }
        } else if tag == *b"mdia" {
            let mut mpos = 0usize;
            while mpos < body.len() {
                let (mtag, mbody, mnext) = read_child_box(body, mpos)?;
                mpos = mnext;
                if mtag == *b"mdhd" && mbody.len() >= 24 {
                    let v = mbody[0];
                    timescale = if v == 1 && mbody.len() >= 24 {
                        read_u32_be(&mbody[20..24])
                    } else {
                        read_u32_be(&mbody[12..16])
                    };
                } else if mtag == *b"hdlr" && mbody.len() >= 24 {
                    handler_type.copy_from_slice(&mbody[8..12]);
                    let name_bytes = &mbody[24..];
                    let end = name_bytes
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(name_bytes.len());
                    handler_name = String::from_utf8_lossy(&name_bytes[..end]).to_string();
                } else if mtag == *b"minf" {
                    let mut ipos = 0usize;
                    while ipos < mbody.len() {
                        let (itag, ibody, inext) = read_child_box(mbody, ipos)?;
                        ipos = inext;
                        if itag == *b"stbl" {
                            let mut spos = 0usize;
                            while spos < ibody.len() {
                                let (stag, sbody, snext) = read_child_box(ibody, spos)?;
                                let sraw = &ibody[spos..snext];
                                spos = snext;
                                if stag == *b"stsz" && sbody.len() >= 12 {
                                    let fixed_size = read_u32_be(&sbody[4..8]);
                                    let count = read_u32_be(&sbody[8..12]) as usize;
                                    if fixed_size > 0 {
                                        sample_sizes = vec![fixed_size; count];
                                    } else {
                                        for i in 0..count {
                                            let off = 12 + i * 4;
                                            if off + 4 <= sbody.len() {
                                                sample_sizes
                                                    .push(read_u32_be(&sbody[off..off + 4]));
                                            }
                                        }
                                    }
                                } else if stag == *b"stss" && sbody.len() >= 8 {
                                    sync_sample_count = Some(read_u32_be(&sbody[4..8]));
                                } else if stag == *b"stsc" && sbody.len() >= 8 {
                                    let count = read_u32_be(&sbody[4..8]) as usize;
                                    for i in 0..count {
                                        let off = 8 + i * 12;
                                        if off + 12 <= sbody.len() {
                                            let first_chunk = read_u32_be(&sbody[off..off + 4]);
                                            let samples_per_chunk =
                                                read_u32_be(&sbody[off + 4..off + 8]);
                                            stsc_entries.push((first_chunk, samples_per_chunk));
                                        }
                                    }
                                } else if stag == *b"co64" {
                                    let mut s = sraw;
                                    let co64 = Co64::decode(&mut s).map_err(|e| {
                                        MediaError::Mp4Atom(format!(
                                            "Co64::decode em MP4 exportado: {e}"
                                        ))
                                    })?;
                                    uses_co64 = true;
                                    co64_offsets = co64.entries;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Valida que todos os offsets/tamanhos de amostra ficam dentro do `mdat` e, se `full_file`
    // foi fornecido, calcula os hashes SHA-256 individuais de cada amostra.
    let mut sample_payload_sha256s = if full_file.is_some() {
        Vec::with_capacity(sample_sizes.len())
    } else {
        Vec::new()
    };
    let mut sample_idx = 0usize;
    for (chunk_idx, &chunk_off) in co64_offsets.iter().enumerate() {
        let chunk_1based = (chunk_idx + 1) as u32;
        let samples_in_chunk = samples_per_chunk_for(&stsc_entries, chunk_1based) as usize;
        let mut cur = chunk_off;
        for _ in 0..samples_in_chunk {
            if sample_idx >= sample_sizes.len() {
                break;
            }
            let sz = u64::from(sample_sizes[sample_idx]);
            let end = cur.checked_add(sz).ok_or(RemuxError::Overflow)?;
            if cur < mdat_start || end > mdat_end {
                return Err(MediaError::InvalidBox(format!(
                    "amostra {sample_idx} da trilha {track_id} aponta fora do mdat"
                ))
                .into());
            }
            if let Some(bytes) = full_file {
                if (end as usize) > bytes.len() {
                    return Err(MediaError::InvalidBox(format!(
                        "amostra {sample_idx} da trilha {track_id} excede tamanho do arquivo"
                    ))
                    .into());
                }
                sample_payload_sha256s.push(sha256_hex(&bytes[cur as usize..end as usize]));
            }
            cur = end;
            sample_idx += 1;
        }
    }

    Ok((
        InspectedExportedTrack {
            track_id,
            tkhd_flags,
            alternate_group,
            handler_type,
            handler_name,
            timescale,
            sample_count: sample_sizes.len() as u32,
            sync_sample_count,
            uses_co64,
            co64_entry_count: co64_offsets.len(),
            elst_entry_count: elst_entries.len(),
            elst_entries,
            sample_payload_sha256s,
        },
        found_uuid,
    ))
}

fn samples_per_chunk_for(stsc: &[(u32, u32)], chunk_1based: u32) -> u32 {
    let mut val = 0u32;
    for &(first_chunk, spc) in stsc {
        if first_chunk <= chunk_1based {
            val = spc;
        } else {
            break;
        }
    }
    val
}

fn build_interleaved_chunks(
    tracks: &[TrackExportPlan],
) -> (Vec<InterleavedChunk>, Vec<Vec<usize>>) {
    // Agrupa ~500 ms por chunk em cada trilha e intercala em ordem temporal (round-robin por tempo).
    let mut per_track_cursors = vec![0usize; tracks.len()];
    let mut chunks = Vec::new();
    let mut track_chunk_indices = vec![Vec::new(); tracks.len()];

    loop {
        let mut progressed = false;
        for (tidx, track) in tracks.iter().enumerate() {
            let start = per_track_cursors[tidx];
            if start >= track.samples.len() {
                continue;
            }
            let target_chunk_dur = u64::from(track.timescale) / 2; // ~0,5 s
            let mut end = start;
            let mut acc_dur = 0u64;
            let mut acc_bytes = 0u64;
            while end < track.samples.len() {
                let s = &track.samples[end];
                acc_dur = acc_dur.saturating_add(u64::from(s.duration));
                acc_bytes = acc_bytes.saturating_add(u64::from(s.size));
                end += 1;
                if acc_dur >= target_chunk_dur || acc_bytes >= (REMUX_STREAM_BUFFER_BYTES as u64) {
                    break;
                }
            }
            let cidx = chunks.len();
            chunks.push(InterleavedChunk {
                track_idx: tidx,
                sample_range: start..end,
                total_bytes: acc_bytes,
            });
            track_chunk_indices[tidx].push(cidx);
            per_track_cursors[tidx] = end;
            progressed = true;
        }
        if !progressed {
            break;
        }
    }

    (chunks, track_chunk_indices)
}

fn build_export_ftyp() -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(24);
    body.extend_from_slice(b"isom");
    body.extend_from_slice(&512u32.to_be_bytes());
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso2");
    body.extend_from_slice(b"avc1");
    body.extend_from_slice(b"mp41");
    wrap_box_32(b"ftyp", &body)
}

fn build_export_moov(
    movie_duration_90k: u64,
    tracks: &[TrackExportPlan],
    chunks: &[InterleavedChunk],
    track_chunk_indices: &[Vec<usize>],
    track_chunk_offsets: &[Vec<u64>],
) -> Result<Vec<u8>, MediaError> {
    let next_track_id = (tracks.len() as u32).saturating_add(1);
    let mvhd = build_mvhd_v1(EXPORT_MOVIE_TIMESCALE_HZ, movie_duration_90k, next_track_id)?;

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    for (tidx, track) in tracks.iter().enumerate() {
        let trak = build_export_trak(
            movie_duration_90k,
            track,
            chunks,
            &track_chunk_indices[tidx],
            &track_chunk_offsets[tidx],
        )?;
        moov_body.extend_from_slice(&trak);
    }

    wrap_box_32(b"moov", &moov_body)
}

fn build_mvhd_v1(timescale: u32, duration: u64, next_track_id: u32) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(112);
    body.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // FullBox v1 (64-bit)
    body.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    body.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    body.extend_from_slice(&timescale.to_be_bytes());
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    body.extend_from_slice(&[0u8; 10]); // reserved
    write_unity_matrix(&mut body);
    body.extend_from_slice(&[0u8; 24]); // pre_defined
    body.extend_from_slice(&next_track_id.to_be_bytes());
    wrap_box_32(b"mvhd", &body)
}

fn build_tkhd_v1(
    track_id: u32,
    duration: u64,
    is_video: bool,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(96);
    // version=1, flags=0x000003 (enabled + in_movie)
    body.extend_from_slice(&[0x01, 0x00, 0x00, 0x03]);
    body.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    body.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    body.extend_from_slice(&track_id.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&[0u8; 8]); // reserved
    body.extend_from_slice(&0i16.to_be_bytes()); // layer
    body.extend_from_slice(&EXPORT_ALTERNATE_GROUP.to_be_bytes()); // alternate_group = 0
    let volume: u16 = if is_video { 0x0000 } else { 0x0100 };
    body.extend_from_slice(&volume.to_be_bytes());
    body.extend_from_slice(&0u16.to_be_bytes()); // reserved
    write_unity_matrix(&mut body);
    let w_fixed = if is_video { width << 16 } else { 0 };
    let h_fixed = if is_video { height << 16 } else { 0 };
    body.extend_from_slice(&w_fixed.to_be_bytes());
    body.extend_from_slice(&h_fixed.to_be_bytes());
    wrap_box_32(b"tkhd", &body)
}

fn build_edts_elst_v1(edits: &[ElstEntryV1]) -> Result<Vec<u8>, MediaError> {
    let mut elst_body = Vec::with_capacity(8 + edits.len() * 20);
    elst_body.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // FullBox v1 (64-bit)
    elst_body.extend_from_slice(&(edits.len() as u32).to_be_bytes());
    for e in edits {
        elst_body.extend_from_slice(&e.segment_duration.to_be_bytes());
        elst_body.extend_from_slice(&e.media_time.to_be_bytes());
        elst_body.extend_from_slice(&1i16.to_be_bytes()); // media_rate_integer = 1
        elst_body.extend_from_slice(&0i16.to_be_bytes()); // media_rate_fraction = 0
    }
    let elst_box = wrap_box_32(b"elst", &elst_body)?;
    // Autovalidação sintática via mp4-atom::Elst::decode.
    let mut slice = elst_box.as_slice();
    Elst::decode(&mut slice).map_err(|e| MediaError::Mp4Atom(format!("Elst::decode: {e}")))?;
    wrap_box_32(b"edts", &elst_box)
}

fn build_mdhd_v1(timescale: u32, duration: u64) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(36);
    body.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // FullBox v1 (64-bit)
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&0u64.to_be_bytes());
    body.extend_from_slice(&timescale.to_be_bytes());
    body.extend_from_slice(&duration.to_be_bytes());
    body.extend_from_slice(&0x55C4u16.to_be_bytes()); // idioma "und"
    body.extend_from_slice(&0u16.to_be_bytes());
    wrap_box_32(b"mdhd", &body)
}

fn build_hdlr(handler_type: &[u8; 4], name: &str) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(24 + name.len() + 1);
    body.extend_from_slice(&[0u8; 4]);
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(handler_type);
    body.extend_from_slice(&[0u8; 12]);
    body.extend_from_slice(name.as_bytes());
    body.push(0);
    wrap_box_32(b"hdlr", &body)
}

fn build_dinf() -> Result<Vec<u8>, MediaError> {
    let url_box = wrap_box_32(b"url ", &[0x00, 0x00, 0x00, 0x01])?;
    let mut dref_body = Vec::with_capacity(8 + url_box.len());
    dref_body.extend_from_slice(&[0u8; 4]);
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let dref = wrap_box_32(b"dref", &dref_body)?;
    wrap_box_32(b"dinf", &dref)
}

fn build_export_trak(
    movie_duration_90k: u64,
    track: &TrackExportPlan,
    chunks: &[InterleavedChunk],
    chunk_indices: &[usize],
    chunk_offsets: &[u64],
) -> Result<Vec<u8>, MediaError> {
    let track_movie_dur: u64 = if track.edits.is_empty() {
        movie_duration_90k
    } else {
        track.edits.iter().map(|e| e.segment_duration).sum()
    };

    let tkhd = build_tkhd_v1(
        track.out_track_id,
        track_movie_dur,
        track.is_video,
        track.width,
        track.height,
    )?;
    let edts = if !track.edits.is_empty() {
        Some(build_edts_elst_v1(&track.edits)?)
    } else {
        None
    };
    let mdhd = build_mdhd_v1(track.timescale, track.media_duration)?;
    let hdlr = build_hdlr(&track.handler_type, &track.handler_name)?;
    let media_hdr = if track.is_video {
        wrap_box_32(b"vmhd", &[0x00, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0])?
    } else {
        wrap_box_32(b"smhd", &[0u8; 8])?
    };
    let dinf = build_dinf()?;
    let stbl = build_export_stbl(track, chunks, chunk_indices, chunk_offsets)?;

    let mut minf_body = Vec::with_capacity(media_hdr.len() + dinf.len() + stbl.len());
    minf_body.extend_from_slice(&media_hdr);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = wrap_box_32(b"minf", &minf_body)?;

    let mut mdia_body = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = wrap_box_32(b"mdia", &mdia_body)?;

    let mut trak_body = Vec::with_capacity(tkhd.len() + mdia.len() + 64);
    trak_body.extend_from_slice(&tkhd);
    if let Some(edts_box) = edts {
        trak_body.extend_from_slice(&edts_box);
    }
    trak_body.extend_from_slice(&mdia);
    wrap_box_32(b"trak", &trak_body)
}

fn build_export_stbl(
    track: &TrackExportPlan,
    chunks: &[InterleavedChunk],
    chunk_indices: &[usize],
    chunk_offsets: &[u64],
) -> Result<Vec<u8>, MediaError> {
    // stts (run-length encoded durations)
    let mut stts_runs: Vec<(u32, u32)> = Vec::new();
    for s in &track.samples {
        if let Some(last) = stts_runs.last_mut() {
            if last.1 == s.duration {
                last.0 = last.0.saturating_add(1);
                continue;
            }
        }
        stts_runs.push((1, s.duration));
    }
    let mut stts_body = Vec::with_capacity(8 + stts_runs.len() * 8);
    stts_body.extend_from_slice(&[0u8; 4]);
    stts_body.extend_from_slice(&(stts_runs.len() as u32).to_be_bytes());
    for (count, delta) in stts_runs {
        stts_body.extend_from_slice(&count.to_be_bytes());
        stts_body.extend_from_slice(&delta.to_be_bytes());
    }
    let stts = wrap_box_32(b"stts", &stts_body)?;

    // stss (apenas vídeo: índices 1-based dos keyframes IDR)
    let stss = if track.is_video {
        let sync_indices: Vec<u32> = track
            .samples
            .iter()
            .enumerate()
            .filter_map(|(i, s)| {
                if s.is_sync {
                    Some((i + 1) as u32)
                } else {
                    None
                }
            })
            .collect();
        let mut stss_body = Vec::with_capacity(8 + sync_indices.len() * 4);
        stss_body.extend_from_slice(&[0u8; 4]);
        stss_body.extend_from_slice(&(sync_indices.len() as u32).to_be_bytes());
        for idx in sync_indices {
            stss_body.extend_from_slice(&idx.to_be_bytes());
        }
        Some(wrap_box_32(b"stss", &stss_body)?)
    } else {
        None
    };

    // stsc (comprimido por runs de samples_per_chunk idênticos)
    let mut stsc_entries: Vec<(u32, u32)> = Vec::new();
    for (pos_in_track, &cidx) in chunk_indices.iter().enumerate() {
        let spc = chunks[cidx].sample_range.len() as u32;
        if let Some(last) = stsc_entries.last() {
            if last.1 == spc {
                continue;
            }
        }
        stsc_entries.push(((pos_in_track + 1) as u32, spc));
    }
    let mut stsc_body = Vec::with_capacity(8 + stsc_entries.len() * 12);
    stsc_body.extend_from_slice(&[0u8; 4]);
    stsc_body.extend_from_slice(&(stsc_entries.len() as u32).to_be_bytes());
    for (first_chunk, spc) in stsc_entries {
        stsc_body.extend_from_slice(&first_chunk.to_be_bytes());
        stsc_body.extend_from_slice(&spc.to_be_bytes());
        stsc_body.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index = 1
    }
    let stsc = wrap_box_32(b"stsc", &stsc_body)?;

    // stsz
    let mut stsz_body = Vec::with_capacity(12 + track.samples.len() * 4);
    stsz_body.extend_from_slice(&[0u8; 4]);
    stsz_body.extend_from_slice(&0u32.to_be_bytes()); // sample_size = 0 (variável)
    stsz_body.extend_from_slice(&(track.samples.len() as u32).to_be_bytes());
    for s in &track.samples {
        stsz_body.extend_from_slice(&s.size.to_be_bytes());
    }
    let stsz = wrap_box_32(b"stsz", &stsz_body)?;

    // co64 (sempre 64-bit para suporte transparente > 4 GiB e tamanho constante entre passagens)
    let mut co64_body = Vec::with_capacity(8 + chunk_offsets.len() * 8);
    co64_body.extend_from_slice(&[0u8; 4]);
    co64_body.extend_from_slice(&(chunk_offsets.len() as u32).to_be_bytes());
    for &off in chunk_offsets {
        co64_body.extend_from_slice(&off.to_be_bytes());
    }
    let co64 = wrap_box_32(b"co64", &co64_body)?;

    let mut body = Vec::with_capacity(
        track.stsd_box.len() + stts.len() + stsc.len() + stsz.len() + co64.len() + 64,
    );
    body.extend_from_slice(&track.stsd_box);
    body.extend_from_slice(&stts);
    if let Some(stss_box) = stss {
        body.extend_from_slice(&stss_box);
    }
    body.extend_from_slice(&stsc);
    body.extend_from_slice(&stsz);
    body.extend_from_slice(&co64);
    wrap_box_32(b"stbl", &body)
}

fn parse_traf_samples(
    traf_body: &[u8],
    source_index: usize,
    moof_start: usize,
    mdat_data_start: usize,
    mdat_data_end: usize,
) -> Result<IndexedTrackFragment, RemuxError> {
    let mut track_id: Option<u32> = None;
    let mut base_decode: Option<u64> = None;
    let mut samples = Vec::new();

    let mut pos = 0usize;
    while pos < traf_body.len() {
        let (tag, body, next_pos) = read_child_box(traf_body, pos)?;
        pos = next_pos;

        if tag == *b"tfhd" {
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("tfhd curto".to_string()).into());
            }
            track_id = Some(read_u32_be(&body[4..8]));
        } else if tag == *b"tfdt" {
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("tfdt curto".to_string()).into());
            }
            let version = body[0];
            base_decode = if version == 1 && body.len() >= 12 {
                Some(read_u64_be(&body[4..12]))
            } else {
                Some(u64::from(read_u32_be(&body[4..8])))
            };
        } else if tag == *b"trun" {
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("trun curto".to_string()).into());
            }
            let flags = u32::from_be_bytes([0, body[1], body[2], body[3]]);
            let count = read_u32_be(&body[4..8]) as usize;
            let mut cur = 8usize;

            let data_offset = if (flags & 0x000001) != 0 {
                let off =
                    i32::from_be_bytes([body[cur], body[cur + 1], body[cur + 2], body[cur + 3]]);
                cur += 4;
                off
            } else {
                return Err(MediaError::InvalidFragment("trun sem data_offset".to_string()).into());
            };

            let first_flags_override = if (flags & 0x000004) != 0 {
                let f = read_u32_be(&body[cur..cur + 4]);
                cur += 4;
                Some(f)
            } else {
                None
            };

            let has_dur = (flags & 0x000100) != 0;
            let has_size = (flags & 0x000200) != 0;
            let has_flags = (flags & 0x000400) != 0;
            let has_cts = (flags & 0x000800) != 0;

            let abs_start = i128::from(moof_start as u64)
                .checked_add(i128::from(data_offset))
                .ok_or(RemuxError::Overflow)?;
            if abs_start < i128::from(mdat_data_start as u64) {
                return Err(MediaError::InvalidFragment("trun antes do mdat".to_string()).into());
            }

            let mut file_cursor = abs_start as u64;
            let mut pts_cursor = base_decode.unwrap_or(0);
            samples.reserve(count);

            for idx in 0..count {
                let dur = if has_dur {
                    let d = read_u32_be(&body[cur..cur + 4]);
                    cur += 4;
                    d
                } else {
                    1
                };
                let size = if has_size {
                    let sz = read_u32_be(&body[cur..cur + 4]);
                    cur += 4;
                    sz
                } else {
                    return Err(MediaError::InvalidFragment(
                        "trun sem sample_size explícito".to_string(),
                    )
                    .into());
                };
                let sflags = if has_flags {
                    let f = read_u32_be(&body[cur..cur + 4]);
                    cur += 4;
                    f
                } else if idx == 0 {
                    first_flags_override.unwrap_or(0)
                } else {
                    0
                };
                if has_cts {
                    cur += 4;
                }

                let end_off = file_cursor
                    .checked_add(u64::from(size))
                    .ok_or(RemuxError::Overflow)?;
                if end_off > (mdat_data_end as u64) {
                    return Err(MediaError::InvalidFragment(
                        "amostra trun excede mdat".to_string(),
                    )
                    .into());
                }

                let is_sync = (sflags & 0x0001_0000) == 0 && (sflags & 0x0200_0000) != 0;
                samples.push(IndexedTrackSample {
                    source_index,
                    file_offset: file_cursor,
                    size,
                    duration: dur,
                    pts_track: pts_cursor,
                    is_sync,
                });

                file_cursor = end_off;
                pts_cursor = pts_cursor
                    .checked_add(u64::from(dur))
                    .ok_or(RemuxError::Overflow)?;
            }
        }
    }

    Ok(IndexedTrackFragment {
        track_id: track_id.ok_or_else(|| MediaError::InvalidBox("traf sem tfhd".to_string()))?,
        base_media_decode_time: base_decode
            .ok_or_else(|| MediaError::InvalidBox("traf sem tfdt".to_string()))?,
        samples,
    })
}

fn parse_init_trak_descriptor(trak_body: &[u8]) -> Result<InitTrackDescriptor, RemuxError> {
    let mut track_id = None;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut timescale = 0u32;
    let mut handler_type = [0u8; 4];
    let mut handler_name = String::new();
    let mut stsd_box = None;

    let mut pos = 0usize;
    while pos < trak_body.len() {
        let (tag, body, next_pos) = read_child_box(trak_body, pos)?;
        pos = next_pos;
        if tag == *b"tkhd" && body.len() >= 84 {
            let v = body[0];
            if v == 1 && body.len() >= 96 {
                track_id = Some(read_u32_be(&body[20..24]));
                width = read_u32_be(&body[88..92]) >> 16;
                height = read_u32_be(&body[92..96]) >> 16;
            } else {
                track_id = Some(read_u32_be(&body[12..16]));
                width = read_u32_be(&body[76..80]) >> 16;
                height = read_u32_be(&body[80..84]) >> 16;
            }
        } else if tag == *b"mdia" {
            let mut mpos = 0usize;
            while mpos < body.len() {
                let (mtag, mbody, mnext) = read_child_box(body, mpos)?;
                mpos = mnext;
                if mtag == *b"mdhd" && mbody.len() >= 20 {
                    let v = mbody[0];
                    timescale = if v == 1 && mbody.len() >= 24 {
                        read_u32_be(&mbody[20..24])
                    } else {
                        read_u32_be(&mbody[12..16])
                    };
                } else if mtag == *b"hdlr" && mbody.len() >= 24 {
                    handler_type.copy_from_slice(&mbody[8..12]);
                    let name_bytes = &mbody[24..];
                    let end = name_bytes
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(name_bytes.len());
                    handler_name = String::from_utf8_lossy(&name_bytes[..end]).to_string();
                } else if mtag == *b"minf" {
                    let mut ipos = 0usize;
                    while ipos < mbody.len() {
                        let (itag, ibody, inext) = read_child_box(mbody, ipos)?;
                        ipos = inext;
                        if itag == *b"stbl" {
                            let mut spos = 0usize;
                            while spos < ibody.len() {
                                let (stag, _sbody, snext) = read_child_box(ibody, spos)?;
                                if stag == *b"stsd" {
                                    stsd_box = Some(ibody[spos..snext].to_vec());
                                }
                                spos = snext;
                            }
                        }
                    }
                }
            }
        }
    }

    let tid = track_id.ok_or_else(|| MediaError::InvalidBox("trak sem tkhd".to_string()))?;
    let stsd = stsd_box.ok_or_else(|| MediaError::InvalidBox("trak sem stsd".to_string()))?;
    Ok(InitTrackDescriptor {
        track_id: tid,
        is_video: handler_type == *b"vide",
        timescale,
        handler_type,
        handler_name,
        width,
        height,
        stsd_box: stsd,
    })
}

fn read_child_box(data: &[u8], pos: usize) -> Result<([u8; 4], &[u8], usize), MediaError> {
    if pos + 8 > data.len() {
        return Err(MediaError::InvalidBox(
            "cabeçalho BMFF truncado".to_string(),
        ));
    }
    let size32 = read_u32_be(&data[pos..pos + 4]);
    let tag = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
    let (header_len, total_len) = if size32 == 1 {
        if pos + 16 > data.len() {
            return Err(MediaError::InvalidBox(
                "largesize BMFF truncado".to_string(),
            ));
        }
        let size64 = read_u64_be(&data[pos + 8..pos + 16]);
        let total = usize::try_from(size64).map_err(|_| MediaError::Overflow)?;
        (16usize, total)
    } else {
        (8usize, size32 as usize)
    };
    if total_len < header_len || pos + total_len > data.len() {
        return Err(MediaError::InvalidBox(
            "tamanho de caixa filha inválido".to_string(),
        ));
    }
    Ok((
        tag,
        &data[pos + header_len..pos + total_len],
        pos + total_len,
    ))
}

fn read_u32_be(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn read_u64_be(b: &[u8]) -> u64 {
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn ms_to_90k(ms: u64) -> u64 {
    ((u128::from(ms) * u128::from(VIDEO_TIMESCALE_HZ as u64)) / 1_000) as u64
}

fn pts_48k_to_90k(pts_48k: u64) -> u64 {
    ((u128::from(pts_48k) * u128::from(VIDEO_TIMESCALE_HZ as u64))
        / u128::from(AUDIO_TIMESCALE_HZ as u64)) as u64
}

fn track_trim_for_id(map: &AudioTrimMap, track_id: u32) -> TrackAudioTrim {
    match track_id {
        TRACK_ID_GAME_AUDIO => map.game,
        TRACK_ID_DISCORD_AUDIO => map.discord,
        TRACK_ID_MIC_AUDIO => map.mic,
        TRACK_ID_MIX_AUDIO => map.mix,
        _ => TrackAudioTrim::default(),
    }
}

fn set_track_trim_for_id(map: &mut AudioTrimMap, track_id: u32, trim: TrackAudioTrim) {
    match track_id {
        TRACK_ID_GAME_AUDIO => map.game = trim,
        TRACK_ID_DISCORD_AUDIO => map.discord = trim,
        TRACK_ID_MIC_AUDIO => map.mic = trim,
        TRACK_ID_MIX_AUDIO => map.mix = trim,
        _ => {}
    }
}

fn parse_break_reason(raw: &str) -> BreakReason {
    match raw {
        "focus" => BreakReason::Focus,
        "loss" => BreakReason::Loss,
        "device" => BreakReason::Device,
        _ => BreakReason::Initial,
    }
}

fn make_part_path(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn is_cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.map(|f| f.load(Ordering::Acquire)).unwrap_or(false)
}

fn write_unity_matrix(buf: &mut Vec<u8>) {
    for val in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        buf.extend_from_slice(&val.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn co64_and_mdat_layout_switches_to_largesize_above_4gib() {
        let chunks = vec![2_200_000_000u64, 2_300_000_000u64]; // 4.5 GB > u32::MAX
        let layout = compute_co64_and_mdat_layout(24, 1_024, &chunks).unwrap();
        assert!(layout.uses_largesize);
        assert_eq!(layout.mdat_header_len, 16);
        assert_eq!(layout.mdat_offset, 1_048);
        assert_eq!(layout.chunk_offsets[0], 1_064);
        assert_eq!(layout.chunk_offsets[1], 1_064 + 2_200_000_000);
        assert!(layout.mdat_total_size > u64::from(u32::MAX));
    }
}
