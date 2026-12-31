use crate::engine::actor::BreakReason;
use crate::engine::clock::{
    hns_to_ms_floor, hns_to_video_90khz, AUDIO_TIMESCALE_HZ, HNS_PER_SECOND, VIDEO_TIMESCALE_HZ,
};
use crate::encode::{EncodedAacPacket, AUDIO_TRACK_IDS};
use crate::media::{
    default_synthetic_aac_asc, AudioTrimMap, FragmentSample, InitSegmentConfig, MediaError,
    TrackAudioTrim, TrackFragmentData, SAMPLE_FLAG_NON_SYNC, SAMPLE_FLAG_SYNC_IDR, TRACK_ID_VIDEO,
};
use crate::store::{
    ManagedBufferRoot, PublishFragmentRequest, PublishedSegment, SegmentWriter, StoreError,
    StoreIndex, ThumbnailPayload,
};
use std::collections::VecDeque;

/// Tipos de NAL unit H.264/AVC (ITU-T H.264 Tabela 7-1).
pub const NAL_TYPE_NON_IDR_SLICE: u8 = 1;
pub const NAL_TYPE_IDR_SLICE: u8 = 5;
pub const NAL_TYPE_SEI: u8 = 6;
pub const NAL_TYPE_SPS: u8 = 7;
pub const NAL_TYPE_PPS: u8 = 8;
pub const NAL_TYPE_AUD: u8 = 9;

/// Duração-alvo padrão de cada segmento `.m4s` (~2 segundos).
pub const DEFAULT_SEGMENT_DURATION_MS: u64 = 2_000;
/// Duração-alvo padrão em ticks de 90 kHz (`2 * 90_000 = 180_000`).
pub const DEFAULT_SEGMENT_DURATION_90K: u64 = DEFAULT_SEGMENT_DURATION_MS * 90;
/// Cadência de menu estático (1 fps = 1 segundo em unidades de 100 ns).
pub const STATIC_MENU_CADENCE_HNS: i64 = HNS_PER_SECOND;
/// Cadência de menu estático em ticks de 90 kHz (`90_000` = 1 segundo).
pub const STATIC_MENU_CADENCE_90K: u64 = VIDEO_TIMESCALE_HZ as u64;

/// Uma NAL unit H.264 individual extraída de um bitstream Annex-B (sem start code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H264NalUnit<'a> {
    pub nal_type: u8,
    pub data: &'a [u8],
}

/// Resultado da conversão de uma unidade de acesso H.264 de Annex-B para AVCC (prefixo BE 4 bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvccAccessUnit {
    /// Payload concatenado no formato AVCC (`[u32_be_len][nal_bytes]...`), sem AUD/SPS/PPS.
    pub avcc_payload: Vec<u8>,
    /// SPS cru (NAL tipo 7, sem start code) quando presente no pacote.
    pub sps: Option<Vec<u8>>,
    /// PPS cru (NAL tipo 8, sem start code) quando presente no pacote.
    pub pps: Option<Vec<u8>>,
    /// `true` se o pacote contém ao menos uma fatia IDR (NAL tipo 5).
    pub is_idr: bool,
    /// Quantidade de NAL units VCL (tipos 1..=5) presentes no payload AVCC.
    pub vcl_nal_count: usize,
}

/// Localiza o próximo start code Annex-B (`00 00 01` ou `00 00 00 01`) a partir de `from`.
/// Retorna `(posição_início_do_start_code, comprimento_do_start_code)`.
fn find_next_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    if data.len() < from + 3 {
        return None;
    }
    let mut i = from;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

/// Extrai todas as NAL units de um bitstream Annex-B suportando start codes de 3 e 4 bytes
/// (inclusive misturados na mesma unidade de acesso).
pub fn parse_annex_b_nalus(bitstream: &[u8]) -> Vec<H264NalUnit<'_>> {
    let mut nalus = Vec::new();
    let mut cursor = match find_next_start_code(bitstream, 0) {
        Some((pos, sc_len)) => pos + sc_len,
        None => return nalus,
    };

    while cursor < bitstream.len() {
        let (nal_end, next_cursor) = match find_next_start_code(bitstream, cursor) {
            Some((next_sc_pos, next_sc_len)) => (next_sc_pos, next_sc_pos + next_sc_len),
            None => (bitstream.len(), bitstream.len()),
        };

        // Remove eventuais zeros extras de alinhamento imediatamente anteriores ao próximo start code.
        let mut trimmed_end = nal_end;
        while trimmed_end > cursor && bitstream[trimmed_end - 1] == 0 {
            // Só remove zeros extras se houver próximo start code (zero_byte padding Annex-B);
            // no fim do buffer preserva payload RBSP válido.
            if nal_end < bitstream.len() {
                trimmed_end -= 1;
            } else {
                break;
            }
        }

        if trimmed_end > cursor {
            let nal_bytes = &bitstream[cursor..trimmed_end];
            let nal_type = nal_bytes[0] & 0x1F;
            nalus.push(H264NalUnit {
                nal_type,
                data: nal_bytes,
            });
        }

        cursor = next_cursor;
    }

    nalus
}

/// Extrai SPS (NAL tipo 7) e PPS (NAL tipo 8) crus (sem start codes) de um bitstream Annex-B.
pub fn extract_sps_pps_from_annex_b(bitstream: &[u8]) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let mut sps = None;
    let mut pps = None;
    for nal in parse_annex_b_nalus(bitstream) {
        match nal.nal_type {
            NAL_TYPE_SPS if sps.is_none() => sps = Some(nal.data.to_vec()),
            NAL_TYPE_PPS if pps.is_none() => pps = Some(nal.data.to_vec()),
            _ => {}
        }
    }
    (sps, pps)
}

/// Converte uma unidade de acesso H.264 em Annex-B para o formato AVCC (prefixos de tamanho
/// big-endian de 4 bytes), extraindo SPS/PPS para o `avcC` do `init.mp4` e sinalizando IDR.
pub fn annex_b_to_avcc(annex_b: &[u8]) -> Result<AvccAccessUnit, MediaError> {
    let nalus = parse_annex_b_nalus(annex_b);
    if nalus.is_empty() {
        return Err(MediaError::InvalidFragment(
            "pacote H.264 Annex-B vazio ou sem start codes válidos".to_string(),
        ));
    }

    let mut avcc_payload = Vec::with_capacity(annex_b.len() + 16);
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;
    let mut is_idr = false;
    let mut vcl_nal_count = 0usize;

    for nal in nalus {
        match nal.nal_type {
            NAL_TYPE_SPS => {
                if sps.is_none() {
                    sps = Some(nal.data.to_vec());
                }
            }
            NAL_TYPE_PPS => {
                if pps.is_none() {
                    pps = Some(nal.data.to_vec());
                }
            }
            NAL_TYPE_AUD => {
                // Access Unit Delimiter é dispensado no empacotamento AVCC/fMP4.
            }
            nal_type => {
                if nal_type == NAL_TYPE_IDR_SLICE {
                    is_idr = true;
                }
                if (1..=5).contains(&nal_type) {
                    vcl_nal_count += 1;
                }
                let nal_len = u32::try_from(nal.data.len()).map_err(|_| MediaError::Overflow)?;
                avcc_payload.extend_from_slice(&nal_len.to_be_bytes());
                avcc_payload.extend_from_slice(nal.data);
            }
        }
    }

    if vcl_nal_count == 0 || avcc_payload.is_empty() {
        return Err(MediaError::InvalidFragment(
            "pacote H.264 Annex-B sem NAL units VCL para amostra AVCC".to_string(),
        ));
    }

    Ok(AvccAccessUnit {
        avcc_payload,
        sps,
        pps,
        is_idr,
        vcl_nal_count,
    })
}

/// Verifica estruturalmente se um payload AVCC (prefixos BE de 4 bytes) é bem-formado e contém
/// ao menos uma NAL unit IDR (tipo 5).
pub fn avcc_contains_idr(avcc_payload: &[u8]) -> Result<bool, MediaError> {
    if avcc_payload.len() < 5 {
        return Err(MediaError::InvalidFragment(
            "payload AVCC truncado (menor que prefixo de 4 bytes + cabeçalho NAL)".to_string(),
        ));
    }

    let mut pos = 0usize;
    let mut found_idr = false;
    while pos < avcc_payload.len() {
        if pos + 4 > avcc_payload.len() {
            return Err(MediaError::InvalidFragment(
                "prefixo de comprimento AVCC truncado".to_string(),
            ));
        }
        let nal_len = u32::from_be_bytes([
            avcc_payload[pos],
            avcc_payload[pos + 1],
            avcc_payload[pos + 2],
            avcc_payload[pos + 3],
        ]) as usize;
        pos += 4;

        if nal_len == 0 || pos + nal_len > avcc_payload.len() {
            return Err(MediaError::InvalidFragment(format!(
                "comprimento NAL AVCC inválido ({nal_len}) na posição {pos}"
            )));
        }

        let nal_type = avcc_payload[pos] & 0x1F;
        if nal_type == NAL_TYPE_IDR_SLICE {
            found_idr = true;
        }
        pos += nal_len;
    }

    Ok(found_idr)
}

/// Prefixação defensiva de SPS/PPS em Annex-B (`00 00 00 01`) quando um MFT de hardware emite
/// um keyframe IDR sem repetir os parameter sets em banda.
pub fn prepend_annex_b_sps_pps_if_missing(
    annex_b: &[u8],
    cached_sps: &[u8],
    cached_pps: &[u8],
) -> Vec<u8> {
    let (in_sps, in_pps) = extract_sps_pps_from_annex_b(annex_b);
    if in_sps.is_some() && in_pps.is_some() {
        return annex_b.to_vec();
    }

    let mut out = Vec::with_capacity(
        annex_b.len() + cached_sps.len() + cached_pps.len() + 8,
    );
    if in_sps.is_none() && !cached_sps.is_empty() {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(cached_sps);
    }
    if in_pps.is_none() && !cached_pps.is_empty() {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(cached_pps);
    }
    out.extend_from_slice(annex_b);
    out
}

/// Timestamp de vídeo normalizado na escala de 90 kHz e em milissegundos relativos à sessão.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NormalizedVideoTimestamp {
    pub relative_100ns: i64,
    pub relative_ms: u64,
    pub pts_90k: u64,
    pub clamped_monotonic: bool,
    pub is_static_keepalive: bool,
}

/// Normalizador monotônico de timestamps de vídeo (100 ns -> 90 kHz) com suporte explícito
/// à cadência de 1 fps em menus estáticos e transições limpas 60 fps <-> 1 fps.
#[derive(Debug, Clone)]
pub struct VideoTimestampSequencer {
    nominal_fps: u32,
    static_cadence_100ns: i64,
    origin_100ns: Option<i64>,
    last_observed_100ns: Option<i64>,
    last_pts_90k: Option<u64>,
}

impl VideoTimestampSequencer {
    pub fn new(nominal_fps: u32) -> Self {
        Self {
            nominal_fps: nominal_fps.max(1),
            static_cadence_100ns: STATIC_MENU_CADENCE_HNS,
            origin_100ns: None,
            last_observed_100ns: None,
            last_pts_90k: None,
        }
    }

    pub fn with_origin_100ns(nominal_fps: u32, origin_100ns: i64) -> Self {
        Self {
            nominal_fps: nominal_fps.max(1),
            static_cadence_100ns: STATIC_MENU_CADENCE_HNS,
            origin_100ns: Some(origin_100ns),
            last_observed_100ns: None,
            last_pts_90k: None,
        }
    }

    /// Duração nominal de um quadro em ticks de 90 kHz (ex.: 1500 para 60 fps, 3000 para 30 fps).
    pub fn default_frame_duration_90k(&self) -> u32 {
        ((VIDEO_TIMESCALE_HZ as u32) / self.nominal_fps.max(1)).max(1)
    }

    /// Duração nominal de um quadro em unidades de 100 ns (ex.: 166_666 para 60 fps).
    pub fn default_frame_duration_100ns(&self) -> i64 {
        (HNS_PER_SECOND / i64::from(self.nominal_fps.max(1))).max(1)
    }

    pub fn origin_100ns(&self) -> Option<i64> {
        self.origin_100ns
    }

    pub fn last_pts_90k(&self) -> Option<u64> {
        self.last_pts_90k
    }

    /// Retorna `true` quando passou >= 1 s sem novo quadro do jogo, acionando o frame de cadência
    /// estática de 1 fps para manter o relógio de vídeo contínuo sem desperdício de disco.
    pub fn should_emit_static_keepalive(&self, now_100ns: i64) -> bool {
        let Some(last) = self.last_observed_100ns else {
            return false;
        };
        now_100ns.saturating_sub(last) >= self.static_cadence_100ns
    }

    /// Normaliza um quadro real capturado (timestamp absoluto/relativo em 100 ns) para 90 kHz.
    pub fn normalize_frame(
        &mut self,
        timestamp_100ns: i64,
    ) -> Result<NormalizedVideoTimestamp, MediaError> {
        self.normalize_inner(timestamp_100ns, false)
    }

    /// Emite um timestamp sintético na cadência de 1 fps quando a tela/menu permanece estática.
    pub fn emit_static_keepalive(
        &mut self,
        now_100ns: i64,
    ) -> Result<Option<NormalizedVideoTimestamp>, MediaError> {
        if !self.should_emit_static_keepalive(now_100ns) {
            return Ok(None);
        }
        self.normalize_inner(now_100ns, true).map(Some)
    }

    /// Limpa o temporizador de cadência estática durante pausa (`Paused(A)`), preservando a origem
    /// da sessão e a monotonicidade de `last_pts_90k`.
    pub fn on_pause(&mut self) {
        self.last_observed_100ns = None;
    }

    fn normalize_inner(
        &mut self,
        timestamp_100ns: i64,
        is_static_keepalive: bool,
    ) -> Result<NormalizedVideoTimestamp, MediaError> {
        let origin = match self.origin_100ns {
            Some(o) => o,
            None => {
                self.origin_100ns = Some(timestamp_100ns);
                timestamp_100ns
            }
        };

        let rel_100ns = timestamp_100ns
            .checked_sub(origin)
            .ok_or(MediaError::Overflow)?;
        if rel_100ns < 0 {
            return Err(MediaError::InvalidMetadata(format!(
                "timestamp de vídeo anterior à origem da sessão: {rel_100ns} (100 ns)"
            )));
        }

        let raw_pts_90k = hns_to_video_90khz(rel_100ns)
            .map_err(|e| MediaError::InvalidMetadata(e.to_string()))? as u64;

        let (pts_90k, clamped_monotonic) = match self.last_pts_90k {
            Some(prev) if raw_pts_90k <= prev => (prev.saturating_add(1), true),
            _ => (raw_pts_90k, false),
        };

        self.last_observed_100ns = Some(timestamp_100ns);
        self.last_pts_90k = Some(pts_90k);

        let relative_ms = hns_to_ms_floor(rel_100ns).max(0) as u64;

        Ok(NormalizedVideoTimestamp {
            relative_100ns: rel_100ns,
            relative_ms,
            pts_90k,
            clamped_monotonic,
            is_static_keepalive,
        })
    }
}

/// Configuração do montador de fragmentos de vídeo `.m4s`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoAssemblerConfig {
    pub width: u32,
    pub height: u32,
    pub nominal_fps: u32,
    pub target_segment_duration_ms: u64,
    pub aac_audio_specific_config: Vec<u8>,
    pub aac_bitrate_bps: u32,
}

impl VideoAssemblerConfig {
    pub fn new(width: u32, height: u32, nominal_fps: u32) -> Self {
        Self {
            width,
            height,
            nominal_fps: nominal_fps.max(1),
            target_segment_duration_ms: DEFAULT_SEGMENT_DURATION_MS,
            aac_audio_specific_config: default_synthetic_aac_asc(),
            aac_bitrate_bps: 128_000,
        }
    }

    pub fn target_duration_90k(&self) -> u64 {
        ((u128::from(self.target_segment_duration_ms.max(1_000)) * u128::from(VIDEO_TIMESCALE_HZ as u64))
            / 1_000) as u64
    }

    pub fn default_frame_duration_90k(&self) -> u32 {
        ((VIDEO_TIMESCALE_HZ as u32) / self.nominal_fps.max(1)).max(1)
    }
}

/// Segmento de vídeo fechado, validado (IDR na 1ª amostra, durações exatas em 90 kHz) e pronto
/// para empacotamento em `.m4s` e publicação no anel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedVideoSegment {
    pub seq: u32,
    pub run_no: u32,
    pub break_reason: BreakReason,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub base_video_pts_90k: u64,
    pub total_duration_90k: u64,
    pub video_track: TrackFragmentData,
}

#[derive(Debug, Clone)]
struct PendingVideoSample {
    pts_90k: u64,
    utc_ms: i64,
    is_idr: bool,
    avcc_payload: Vec<u8>,
}

/// Acumulador de unidades de acesso H.264 normalizadas em segmentos fechados de ~2 s,
/// garantindo que **todo `.m4s` comece em um IDR válido**, gerenciando `run_no` / `break_reason`
/// na retomada de `Paused(A)` e expondo `InitSegmentConfig` assim que SPS/PPS são extraídos.
#[derive(Debug, Clone)]
pub struct VideoFragmentAssembler {
    cfg: VideoAssemblerConfig,
    next_seq: u32,
    current_run_no: u32,
    pending_break_reason: BreakReason,
    awaiting_idr: bool,
    cached_sps: Option<Vec<u8>>,
    cached_pps: Option<Vec<u8>>,
    init_emitted: bool,
    dropped_non_idr_before_sync: u64,
    open_run_no: u32,
    open_break_reason: BreakReason,
    open_samples: Vec<PendingVideoSample>,
}

impl VideoFragmentAssembler {
    pub fn new(cfg: VideoAssemblerConfig) -> Self {
        Self {
            cfg,
            next_seq: 1,
            current_run_no: 1,
            pending_break_reason: BreakReason::Initial,
            awaiting_idr: true,
            cached_sps: None,
            cached_pps: None,
            init_emitted: false,
            dropped_non_idr_before_sync: 0,
            open_run_no: 1,
            open_break_reason: BreakReason::Initial,
            open_samples: Vec::new(),
        }
    }

    pub fn dropped_non_idr_before_sync(&self) -> u64 {
        self.dropped_non_idr_before_sync
    }

    pub fn current_run_no(&self) -> u32 {
        self.current_run_no
    }

    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }

    pub fn is_awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    pub fn cached_sps_pps(&self) -> Option<(&[u8], &[u8])> {
        match (&self.cached_sps, &self.cached_pps) {
            (Some(sps), Some(pps)) => Some((sps.as_slice(), pps.as_slice())),
            _ => None,
        }
    }

    /// Retorna `Some(InitSegmentConfig)` assim que SPS e PPS foram extraídos do bitstream H.264.
    pub fn init_config(&self) -> Option<InitSegmentConfig> {
        let (sps, pps) = self.cached_sps_pps()?;
        Some(InitSegmentConfig {
            width: self.cfg.width,
            height: self.cfg.height,
            sps: sps.to_vec(),
            pps: pps.to_vec(),
            aac_audio_specific_config: self.cfg.aac_audio_specific_config.clone(),
            aac_bitrate_bps: self.cfg.aac_bitrate_bps,
        })
    }

    /// Retorna `Some(InitSegmentConfig)` uma única vez assim que `init.mp4` estiver pronto para
    /// gravação na sessão atual.
    pub fn take_pending_init_config(&mut self) -> Option<InitSegmentConfig> {
        if self.init_emitted {
            return None;
        }
        let cfg = self.init_config()?;
        self.init_emitted = true;
        Some(cfg)
    }

    /// Indica ao encoder (`CODECAPI_AVEncVideoForceKeyFrame`) se o próximo quadro deve ser
    /// forçado como keyframe IDR — seja na abertura inicial, na retomada de `Paused(A)`, ou ao
    /// atingir a fronteira de segmento (~2 s).
    pub fn should_request_idr(&self, next_pts_90k: u64) -> bool {
        if self.awaiting_idr {
            return true;
        }
        let Some(first) = self.open_samples.first() else {
            return true;
        };
        next_pts_90k.saturating_sub(first.pts_90k) >= self.cfg.target_duration_90k()
    }

    /// Fecha o segmento em aberto antes de uma pausa (`Paused(A)`), incrementa `run_no` e exige
    /// um novo IDR na retomada com o `BreakReason` informado.
    pub fn notify_resume_from_pause(
        &mut self,
        break_reason: BreakReason,
    ) -> Result<Option<SealedVideoSegment>, MediaError> {
        let sealed = self.flush_open_segment()?;
        self.current_run_no = self.current_run_no.saturating_add(1);
        self.pending_break_reason = break_reason;
        self.awaiting_idr = true;
        Ok(sealed)
    }

    /// Recebe um pacote H.264 Annex-B já codificado, converte para AVCC, extrai SPS/PPS,
    /// descarta P-frames anteriores ao primeiro IDR e fecha o segmento anterior quando um novo IDR
    /// abre a fronteira de ~2 s.
    pub fn push_annex_b_packet(
        &mut self,
        annex_b: &[u8],
        pts_90k: u64,
        utc_ms: i64,
    ) -> Result<Option<SealedVideoSegment>, MediaError> {
        let avcc = annex_b_to_avcc(annex_b)?;
        if let Some(sps) = avcc.sps {
            self.cached_sps = Some(sps);
        }
        if let Some(pps) = avcc.pps {
            self.cached_pps = Some(pps);
        }
        self.push_avcc_sample(avcc.avcc_payload, avcc.is_idr, pts_90k, utc_ms)
    }

    /// Recebe uma amostra já normalizada em AVCC (com validação estrita de IDR).
    pub fn push_avcc_sample(
        &mut self,
        avcc_payload: Vec<u8>,
        declared_idr: bool,
        pts_90k: u64,
        utc_ms: i64,
    ) -> Result<Option<SealedVideoSegment>, MediaError> {
        let payload_has_idr = avcc_contains_idr(&avcc_payload)?;
        let is_idr = declared_idr && payload_has_idr;

        if self.awaiting_idr {
            if !is_idr {
                self.dropped_non_idr_before_sync =
                    self.dropped_non_idr_before_sync.saturating_add(1);
                return Ok(None);
            }
            self.awaiting_idr = false;
            self.open_run_no = self.current_run_no;
            self.open_break_reason = self.pending_break_reason;
            self.open_samples.push(PendingVideoSample {
                pts_90k,
                utc_ms,
                is_idr: true,
                avcc_payload,
            });
            return Ok(None);
        }

        // Garante monotonicidade estrita dentro do segmento em aberto.
        if let Some(last) = self.open_samples.last() {
            if pts_90k <= last.pts_90k {
                return Err(MediaError::InvalidFragment(format!(
                    "PTS de vídeo não monotônico: {} <= {}",
                    pts_90k, last.pts_90k
                )));
            }
        }

        // Se chegou um IDR após atingir a duração-alvo (~2 s), fecha o segmento atual com
        // fronteira exata em `pts_90k` (zero lacuna e zero deriva!) e inicia o próximo com este IDR.
        let mut sealed = None;
        if is_idr {
            if let Some(first) = self.open_samples.first() {
                if pts_90k.saturating_sub(first.pts_90k) >= self.cfg.target_duration_90k() {
                    sealed = Some(self.finalize_open_segment(Some((pts_90k, utc_ms)))?);
                    self.open_run_no = self.current_run_no;
                    self.open_break_reason = self.pending_break_reason;
                }
            }
        }

        self.open_samples.push(PendingVideoSample {
            pts_90k,
            utc_ms,
            is_idr,
            avcc_payload,
        });

        Ok(sealed)
    }

    /// Fecha e retorna o segmento atualmente acumulado (para pausa, parada ou drain do encoder).
    pub fn flush_open_segment(&mut self) -> Result<Option<SealedVideoSegment>, MediaError> {
        if self.open_samples.is_empty() {
            return Ok(None);
        }
        let sealed = self.finalize_open_segment(None)?;
        self.awaiting_idr = true;
        Ok(Some(sealed))
    }

    /// Gera um snapshot **não destrutivo** do prefixo aberto em memória até `max_pts_90k`
    /// para jobs `SaveLast` (`state='awaiting_tail'`), sem aguardar novo IDR de fechamento e sem
    /// perturbar a gravação contínua do segmento ativo no anel.
    pub fn snapshot_open_prefix_for_save_last(
        &self,
        max_pts_90k: Option<u64>,
        fallback_end_utc_ms: i64,
    ) -> Result<Option<SealedVideoSegment>, MediaError> {
        if self.open_samples.is_empty() {
            return Ok(None);
        }

        let selected: Vec<&PendingVideoSample> = self
            .open_samples
            .iter()
            .filter(|s| max_pts_90k.map_or(true, |limit| s.pts_90k <= limit))
            .collect();
        if selected.is_empty() {
            return Ok(None);
        }

        let first = selected[0];
        if !first.is_idr || !avcc_contains_idr(&first.avcc_payload)? {
            return Err(MediaError::InvalidFragment(
                "primeiro quadro do snapshot SaveLast deve ser IDR válido".to_string(),
            ));
        }

        let base_video_pts_90k = first.pts_90k;
        let start_utc_ms = first.utc_ms;
        let fallback_dur_90k = u64::from(self.cfg.default_frame_duration_90k());

        let mut samples = Vec::with_capacity(selected.len());
        let mut total_duration_90k: u64 = 0;
        let mut last_observed_dur_90k = fallback_dur_90k;

        for idx in 0..selected.len() {
            let cur = selected[idx];
            let dur_90k: u64 = if idx + 1 < selected.len() {
                let delta = selected[idx + 1]
                    .pts_90k
                    .checked_sub(cur.pts_90k)
                    .ok_or(MediaError::Overflow)?;
                if delta == 0 {
                    return Err(MediaError::InvalidFragment(
                        "duração zero entre amostras consecutivas no snapshot SaveLast".to_string(),
                    ));
                }
                last_observed_dur_90k = delta;
                delta
            } else {
                last_observed_dur_90k.max(1)
            };

            let dur_u32 = u32::try_from(dur_90k).map_err(|_| MediaError::Overflow)?;
            total_duration_90k = total_duration_90k
                .checked_add(dur_90k)
                .ok_or(MediaError::Overflow)?;

            samples.push(FragmentSample {
                duration: dur_u32,
                flags: if cur.is_idr {
                    SAMPLE_FLAG_SYNC_IDR
                } else {
                    SAMPLE_FLAG_NON_SYNC
                },
                data: cur.avcc_payload.clone(),
            });
        }

        let start_ms = pts_90k_to_ms(base_video_pts_90k);
        let computed_end_ms = pts_90k_to_ms(base_video_pts_90k.saturating_add(total_duration_90k));
        let end_ms = computed_end_ms.max(start_ms.saturating_add(1));
        let duration_ms = end_ms.saturating_sub(start_ms) as i64;
        let end_utc_ms = fallback_end_utc_ms.max(start_utc_ms.saturating_add(duration_ms.max(1)));

        Ok(Some(SealedVideoSegment {
            seq: self.next_seq,
            run_no: self.open_run_no,
            break_reason: self.open_break_reason,
            start_ms,
            end_ms,
            start_utc_ms,
            end_utc_ms,
            base_video_pts_90k,
            total_duration_90k,
            video_track: TrackFragmentData {
                track_id: TRACK_ID_VIDEO,
                base_media_decode_time: base_video_pts_90k,
                samples,
            },
        }))
    }

    fn finalize_open_segment(
        &mut self,
        next_boundary: Option<(u64, i64)>,
    ) -> Result<SealedVideoSegment, MediaError> {
        let pending = std::mem::take(&mut self.open_samples);
        let first = pending.first().ok_or_else(|| {
            MediaError::InvalidFragment("tentativa de selar segmento de vídeo vazio".to_string())
        })?;
        if !first.is_idr || !avcc_contains_idr(&first.avcc_payload)? {
            return Err(MediaError::InvalidFragment(
                "primeiro quadro de um segmento .m4s deve ser IDR válido".to_string(),
            ));
        }

        let base_video_pts_90k = first.pts_90k;
        let start_utc_ms = first.utc_ms;
        let fallback_dur_90k = u64::from(self.cfg.default_frame_duration_90k());

        let mut samples = Vec::with_capacity(pending.len());
        let mut total_duration_90k: u64 = 0;
        let mut last_observed_dur_90k = fallback_dur_90k;

        for idx in 0..pending.len() {
            let cur = &pending[idx];
            let dur_90k: u64 = if idx + 1 < pending.len() {
                let delta = pending[idx + 1]
                    .pts_90k
                    .checked_sub(cur.pts_90k)
                    .ok_or(MediaError::Overflow)?;
                if delta == 0 {
                    return Err(MediaError::InvalidFragment(
                        "duração zero entre amostras consecutivas de vídeo".to_string(),
                    ));
                }
                last_observed_dur_90k = delta;
                delta
            } else if let Some((next_pts_90k, _)) = next_boundary {
                let delta = next_pts_90k
                    .checked_sub(cur.pts_90k)
                    .ok_or(MediaError::Overflow)?;
                delta.max(1)
            } else {
                last_observed_dur_90k.max(1)
            };

            let dur_u32 = u32::try_from(dur_90k).map_err(|_| MediaError::Overflow)?;
            total_duration_90k = total_duration_90k
                .checked_add(dur_90k)
                .ok_or(MediaError::Overflow)?;

            samples.push(FragmentSample {
                duration: dur_u32,
                flags: if cur.is_idr {
                    SAMPLE_FLAG_SYNC_IDR
                } else {
                    SAMPLE_FLAG_NON_SYNC
                },
                data: cur.avcc_payload.clone(),
            });
        }

        let start_ms = pts_90k_to_ms(base_video_pts_90k);
        let computed_end_ms = pts_90k_to_ms(base_video_pts_90k.saturating_add(total_duration_90k));
        let end_ms = computed_end_ms.max(start_ms.saturating_add(1));

        let duration_ms = end_ms.saturating_sub(start_ms) as i64;
        let end_utc_ms = match next_boundary {
            Some((_, next_utc_ms)) if next_utc_ms > start_utc_ms => next_utc_ms,
            _ => start_utc_ms.saturating_add(duration_ms.max(1)),
        };

        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);

        Ok(SealedVideoSegment {
            seq,
            run_no: self.open_run_no,
            break_reason: self.open_break_reason,
            start_ms,
            end_ms,
            start_utc_ms,
            end_utc_ms,
            base_video_pts_90k,
            total_duration_90k,
            video_track: TrackFragmentData {
                track_id: TRACK_ID_VIDEO,
                base_media_decode_time: base_video_pts_90k,
                samples,
            },
        })
    }
}

/// Converte ticks de 90 kHz para milissegundos inteiros usando aritmética de 128 bits.
pub fn pts_90k_to_ms(pts_90k: u64) -> u64 {
    ((u128::from(pts_90k) * 1_000) / u128::from(VIDEO_TIMESCALE_HZ as u64)) as u64
}

/// Converte ticks de 90 kHz diretamente para escala de áudio 48 kHz em 128 bits (sem acúmulo de erro).
pub fn pts_90k_to_48k(pts_90k: u64) -> u64 {
    ((u128::from(pts_90k) * u128::from(AUDIO_TIMESCALE_HZ as u64))
        / u128::from(VIDEO_TIMESCALE_HZ as u64)) as u64
}

/// Acumulador sincronizado das 4 trilhas AAC-LC (`2=Jogo`, `3=Discord`, `4=Microfone`, `5=Mix`)
/// que atribui cada unidade AAC por PTS inicial a **exatamente um** fragmento `.m4s` e calcula
/// o `AudioTrimMap` explícito (priming MDCT no início de cada `run_no` e padding no drain).
#[derive(Debug, Default, Clone)]
pub struct AudioFragmentSegmenter {
    queues: [VecDeque<EncodedAacPacket>; 4],
    last_enqueued_pts_48k: [Option<(u32, u64)>; 4],
}

impl AudioFragmentSegmenter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn queued_packets_per_track(&self) -> [usize; 4] {
        [
            self.queues[0].len(),
            self.queues[1].len(),
            self.queues[2].len(),
            self.queues[3].len(),
        ]
    }

    /// Enfileira um lote de pacotes codificados das 4 trilhas AAC-LC, validando monotonicidade
    /// de `pts_48k` dentro de cada `run_no`.
    pub fn push_encoded_batch(
        &mut self,
        batch: [Vec<EncodedAacPacket>; 4],
    ) -> Result<(), MediaError> {
        for (idx, packets) in batch.into_iter().enumerate() {
            let expected_track_id = AUDIO_TRACK_IDS[idx];
            for pkt in packets {
                if pkt.track_id != expected_track_id {
                    return Err(MediaError::InvalidFragment(format!(
                        "track_id AAC inesperado ({}, esperado {expected_track_id})",
                        pkt.track_id
                    )));
                }
                if pkt.raw_aac.is_empty() || pkt.duration_48k == 0 {
                    return Err(MediaError::InvalidFragment(format!(
                        "pacote AAC vazio ou duração zero na trilha {}",
                        pkt.track_id
                    )));
                }
                if let Some((prev_run, prev_pts)) = self.last_enqueued_pts_48k[idx] {
                    if pkt.run_no == prev_run && pkt.pts_48k <= prev_pts {
                        return Err(MediaError::InvalidFragment(format!(
                            "PTS AAC não monotônico na trilha {}: {} <= {}",
                            pkt.track_id, pkt.pts_48k, prev_pts
                        )));
                    }
                }
                self.last_enqueued_pts_48k[idx] = Some((pkt.run_no, pkt.pts_48k));
                self.queues[idx].push_back(pkt);
            }
        }
        Ok(())
    }

    /// Extrai as trilhas AAC correspondentes à fronteira de um `SealedVideoSegment` e calcula
    /// `AudioTrimMap` com as quatro entradas explícitas (incluindo zeros).
    ///
    /// - Em rotação contínua (`is_run_closing_drain == false`), cada pacote AAC com
    ///   `run_no == sealed.run_no` e `pts_48k < end_pts_48k` é atribuído a este fragmento.
    /// - No fechamento de um trecho (`is_run_closing_drain == true`, pausa `Paused(A)` ou parada),
    ///   todos os pacotes remanescentes do `sealed.run_no` drenados do MFT são incluídos com
    ///   seus respectivos `trailing_trim_samples`.
    pub fn take_tracks_for_video_segment(
        &mut self,
        sealed: &SealedVideoSegment,
        is_run_closing_drain: bool,
    ) -> (Vec<TrackFragmentData>, AudioTrimMap) {
        let video_end_90k = sealed
            .base_video_pts_90k
            .saturating_add(sealed.total_duration_90k);
        let end_pts_48k = pts_90k_to_48k(video_end_90k);

        let mut tracks = Vec::with_capacity(4);
        let mut trims = [TrackAudioTrim::default(); 4];

        for idx in 0..4 {
            let queue = &mut self.queues[idx];
            // Descarta eventuais pacotes órfãos de runs anteriores já encerrados.
            while let Some(front) = queue.front() {
                if front.run_no < sealed.run_no {
                    queue.pop_front();
                } else {
                    break;
                }
            }

            let mut taken: Vec<EncodedAacPacket> = Vec::new();
            while let Some(front) = queue.front() {
                if front.run_no != sealed.run_no {
                    break;
                }
                if !is_run_closing_drain && front.pts_48k >= end_pts_48k {
                    break;
                }
                if let Some(pkt) = queue.pop_front() {
                    taken.push(pkt);
                }
            }

            if let (Some(first), Some(last)) = (taken.first(), taken.last()) {
                trims[idx] = TrackAudioTrim {
                    start_samples: first.priming_trim_samples,
                    end_samples: last.trailing_trim_samples,
                };
                let base_decode = first.pts_48k;
                let samples = taken
                    .into_iter()
                    .map(|pkt| FragmentSample {
                        duration: pkt.duration_48k,
                        flags: SAMPLE_FLAG_SYNC_IDR,
                        data: pkt.raw_aac,
                    })
                    .collect();
                tracks.push(TrackFragmentData {
                    track_id: AUDIO_TRACK_IDS[idx],
                    base_media_decode_time: base_decode,
                    samples,
                });
            }
        }

        let audio_trims = AudioTrimMap {
            game: trims[0],
            discord: trims[1],
            mic: trims[2],
            mix: trims[3],
        };

        (tracks, audio_trims)
    }

    /// Snapshot **não destrutivo** das trilhas AAC na fila para o intervalo de um snapshot
    /// `SaveLast` (`SealedVideoSegment`), sem remover pacotes das filas da gravação contínua.
    pub fn snapshot_tracks_for_video_segment(
        &self,
        sealed: &SealedVideoSegment,
    ) -> (Vec<TrackFragmentData>, AudioTrimMap) {
        let video_end_90k = sealed
            .base_video_pts_90k
            .saturating_add(sealed.total_duration_90k);
        let end_pts_48k = pts_90k_to_48k(video_end_90k);

        let mut tracks = Vec::with_capacity(4);
        let mut trims = [TrackAudioTrim::default(); 4];

        for idx in 0..4 {
            let taken: Vec<&EncodedAacPacket> = self.queues[idx]
                .iter()
                .filter(|pkt| pkt.run_no == sealed.run_no && pkt.pts_48k < end_pts_48k)
                .collect();

            if let (Some(first), Some(last)) = (taken.first(), taken.last()) {
                trims[idx] = TrackAudioTrim {
                    start_samples: first.priming_trim_samples,
                    end_samples: last.trailing_trim_samples,
                };
                let base_decode = first.pts_48k;
                let samples = taken
                    .into_iter()
                    .map(|pkt| FragmentSample {
                        duration: pkt.duration_48k,
                        flags: SAMPLE_FLAG_SYNC_IDR,
                        data: pkt.raw_aac.clone(),
                    })
                    .collect();
                tracks.push(TrackFragmentData {
                    track_id: AUDIO_TRACK_IDS[idx],
                    base_media_decode_time: base_decode,
                    samples,
                });
            }
        }

        let audio_trims = AudioTrimMap {
            game: trims[0],
            discord: trims[1],
            mic: trims[2],
            mix: trims[3],
        };

        (tracks, audio_trims)
    }
}

/// Publica um `SealedVideoSegment` (com trilhas de áudio opcionais quando presentes) diretamente
/// no buffer circular gerenciado usando `SegmentWriter::write_and_publish_fragment`.
#[allow(clippy::too_many_arguments)]
pub fn publish_sealed_video_segment(
    writer: &SegmentWriter,
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    session_id: i64,
    sealed: &SealedVideoSegment,
    extra_audio_tracks: Vec<TrackFragmentData>,
    source_mask: u8,
    audio_trims: AudioTrimMap,
    config_hash_sha256: [u8; 32],
    thumbnails: Vec<ThumbnailPayload>,
    awaiting_tail_export_ids: Vec<i64>,
) -> Result<PublishedSegment, StoreError> {
    let mut tracks = Vec::with_capacity(1 + extra_audio_tracks.len());
    tracks.push(sealed.video_track.clone());
    tracks.extend(extra_audio_tracks);

    let req = PublishFragmentRequest {
        session_id,
        seq: sealed.seq,
        run_no: sealed.run_no,
        break_reason: sealed.break_reason,
        start_ms: sealed.start_ms,
        end_ms: sealed.end_ms,
        start_utc_ms: sealed.start_utc_ms,
        end_utc_ms: sealed.end_utc_ms,
        source_mask,
        audio_trims,
        config_hash_sha256,
        tracks,
        thumbnails,
        awaiting_tail_export_ids,
    };

    writer.write_and_publish_fragment(index, managed_root, &req)
}

/// Publica um fragmento fMP4 completo de 5 trilhas (`1=Vídeo`, `2=Jogo`, `3=Discord`,
/// `4=Microfone`, `5=Mix`) extraindo as unidades AAC alinhadas do `AudioFragmentSegmenter`
/// junto com o `AudioTrimMap` explícito (priming MDCT + padding de drain).
#[allow(clippy::too_many_arguments)]
pub fn publish_sealed_five_track_segment(
    writer: &SegmentWriter,
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    session_id: i64,
    sealed: &SealedVideoSegment,
    audio_segmenter: &mut AudioFragmentSegmenter,
    is_run_closing_drain: bool,
    source_mask: u8,
    config_hash_sha256: [u8; 32],
    thumbnails: Vec<ThumbnailPayload>,
    awaiting_tail_export_ids: Vec<i64>,
) -> Result<PublishedSegment, StoreError> {
    let (audio_tracks, audio_trims) =
        audio_segmenter.take_tracks_for_video_segment(sealed, is_run_closing_drain);
    publish_sealed_video_segment(
        writer,
        index,
        managed_root,
        session_id,
        sealed,
        audio_tracks,
        source_mask,
        audio_trims,
        config_hash_sha256,
        thumbnails,
        awaiting_tail_export_ids,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_3_and_4_byte_annex_b_start_codes() {
        let mut bs = Vec::new();
        bs.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x4D, 0x40, 0x28]); // 4-byte SPS
        bs.extend_from_slice(&[0, 0, 1, 0x68, 0xEE, 0x3C, 0x80]); // 3-byte PPS
        bs.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21]); // 4-byte IDR

        let nalus = parse_annex_b_nalus(&bs);
        assert_eq!(nalus.len(), 3);
        assert_eq!(nalus[0].nal_type, NAL_TYPE_SPS);
        assert_eq!(nalus[0].data, &[0x67, 0x4D, 0x40, 0x28]);
        assert_eq!(nalus[1].nal_type, NAL_TYPE_PPS);
        assert_eq!(nalus[1].data, &[0x68, 0xEE, 0x3C, 0x80]);
        assert_eq!(nalus[2].nal_type, NAL_TYPE_IDR_SLICE);
        assert_eq!(nalus[2].data, &[0x65, 0x88, 0x84, 0x21]);
    }
}
