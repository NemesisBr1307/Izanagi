use crate::daemon::clock::VIDEO_TIMESCALE_HZ;
use crate::media::{
    parse_init_track_descriptors, pts_90k_to_ms, read_fragment_sample_index, IndexedFragment,
    IndexedTrackSample, TRACK_ID_VIDEO,
};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Resolução máxima padrão do frame RGBA enviado à textura `egui` do preview.
/// 768×432 a 30 fps reduz drasticamente o uso de GPU/RAM (~1,3 MB/frame, ~40 MB/s) mantendo nitidez no player 16:9.
pub const DEFAULT_PREVIEW_MAX_WIDTH: u32 = 768;
pub const DEFAULT_PREVIEW_MAX_HEIGHT: u32 = 432;
/// Taxa máxima de quadros do preview (30 fps = intervalo mínimo de ~33 ms).
pub const DEFAULT_PREVIEW_MAX_FPS: u32 = 30;
pub const DEFAULT_PREVIEW_FRAME_INTERVAL_MS: u64 = 33;
/// Teto em bytes do cache LRU de cabeçalhos/índices `.m4s` no leitor de preview (24 MiB).
pub const DEFAULT_FRAGMENT_CACHE_MAX_BYTES: usize = 24 * 1024 * 1024;
/// Tempo pausado ocioso até liberar automaticamente o MFT H.264 e o cache de índices (15 s).
pub const DEFAULT_PREVIEW_IDLE_RELEASE_SECS: u64 = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewDecodeError {
    UnsupportedPlatform,
    Io(String),
    InvalidMedia(String),
    DecoderUnavailable(String),
    DecodeFailed(String),
}

impl std::fmt::Display for PreviewDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                write!(f, "decodificação H.264 via Media Foundation disponível apenas no Windows")
            }
            Self::Io(m) => write!(f, "erro de E/S no preview: {m}"),
            Self::InvalidMedia(m) => write!(f, "mídia inválida para preview: {m}"),
            Self::DecoderUnavailable(m) => write!(f, "decodificador H.264 indisponível: {m}"),
            Self::DecodeFailed(m) => write!(f, "falha na decodificação H.264: {m}"),
        }
    }
}

impl std::error::Error for PreviewDecodeError {}

/// Configuração H.264 extraída da caixa `avcC` de `init.mp4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvcDecoderConfig {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub length_size: usize,
    pub width: u32,
    pub height: u32,
}

/// Frame de vídeo decodificado pronto para upload na textura da UI (`ColorImage::from_rgba_unmultiplied`).
#[derive(Debug, Clone)]
pub struct DecodedPreviewFrame {
    pub session_id: i64,
    pub pts_ms: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Segmento pronto da sessão com caminho absoluto resolvido pelo daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewSegmentSource {
    pub segment_id: i64,
    pub seq: u32,
    pub run_no: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub path: PathBuf,
}

/// Layout de mídia de uma sessão pronto para leitura sob demanda no worker de preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMediaLayout {
    pub session_id: i64,
    pub init_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub segments: Vec<PreviewSegmentSource>,
}

/// Relógio mestre do preview de reprodução na aba `Timeline & Clipes`.
///
/// Hoje avança pelo relógio monotônico do sistema (`Instant`) respeitando a cadência real de PTS
/// dos frames H.264; o campo `audio_master_pts_ms` já deixa o gancho pronto para sincronizar
/// com um renderizador de áudio AAC (WASAPI) na próxima etapa sem alterar a arquitetura do player.
#[derive(Debug, Clone)]
pub struct PreviewPlaybackClock {
    playing: bool,
    media_ms: u64,
    range_min_ms: u64,
    range_max_ms: u64,
    wall_anchor: Option<Instant>,
    anchor_media_ms: u64,
    audio_master_pts_ms: Option<u64>,
}

impl Default for PreviewPlaybackClock {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

impl PreviewPlaybackClock {
    pub fn new(range_min_ms: u64, range_max_ms: u64) -> Self {
        let clamped_max = range_max_ms.max(range_min_ms);
        Self {
            playing: false,
            media_ms: range_min_ms,
            range_min_ms,
            range_max_ms: clamped_max,
            wall_anchor: None,
            anchor_media_ms: range_min_ms,
            audio_master_pts_ms: None,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn media_ms(&self) -> u64 {
        self.media_ms
    }

    pub fn bounds(&self) -> (u64, u64) {
        (self.range_min_ms, self.range_max_ms)
    }

    pub fn set_bounds(&mut self, min_ms: u64, max_ms: u64) {
        self.range_min_ms = min_ms;
        self.range_max_ms = max_ms.max(min_ms);
        self.media_ms = self.media_ms.clamp(self.range_min_ms, self.range_max_ms);
        if self.playing {
            self.anchor_media_ms = self.media_ms;
            self.wall_anchor = Some(Instant::now());
        }
    }

    /// Gancho para futura sincronização com renderizador AAC WASAPI como relógio mestre.
    pub fn set_audio_master_pts(&mut self, pts_ms: Option<u64>) {
        self.audio_master_pts_ms = pts_ms;
    }

    pub fn play(&mut self, now: Instant) {
        if self.range_max_ms <= self.range_min_ms {
            self.playing = false;
            self.wall_anchor = None;
            return;
        }
        if self.media_ms >= self.range_max_ms {
            self.media_ms = self.range_min_ms;
        }
        self.playing = true;
        self.anchor_media_ms = self.media_ms;
        self.wall_anchor = Some(now);
    }

    pub fn pause(&mut self, now: Instant) {
        if self.playing {
            let _ = self.advance(now);
        }
        self.playing = false;
        self.wall_anchor = None;
    }

    pub fn toggle(&mut self, now: Instant) -> bool {
        if self.playing {
            self.pause(now);
        } else {
            self.play(now);
        }
        self.playing
    }

    pub fn seek(&mut self, target_ms: u64, now: Instant) -> u64 {
        let clamped = target_ms.clamp(self.range_min_ms, self.range_max_ms);
        self.media_ms = clamped;
        self.anchor_media_ms = clamped;
        if self.playing {
            self.wall_anchor = Some(now);
        } else {
            self.wall_anchor = None;
        }
        clamped
    }

    /// Avança o relógio de reprodução; retorna `(media_ms_atual, atingiu_fim)`.
    pub fn advance(&mut self, now: Instant) -> (u64, bool) {
        if !self.playing {
            return (self.media_ms, false);
        }
        let raw_ms = if let Some(audio_ms) = self.audio_master_pts_ms {
            audio_ms
        } else {
            let anchor = self.wall_anchor.get_or_insert(now);
            let elapsed_ms = now.saturating_duration_since(*anchor).as_millis() as u64;
            self.anchor_media_ms.saturating_add(elapsed_ms)
        };

        if raw_ms >= self.range_max_ms {
            self.media_ms = self.range_max_ms;
            self.playing = false;
            self.wall_anchor = None;
            return (self.media_ms, true);
        }

        self.media_ms = raw_ms.max(self.range_min_ms);
        (self.media_ms, false)
    }
}

/// Extrai `SPS`, `PPS` e `length_size` da caixa `avcC` dentro de `init.mp4`.
pub fn extract_avcc_from_init_mp4(init_bytes: &[u8]) -> Result<AvcDecoderConfig, PreviewDecodeError> {
    let tracks = parse_init_track_descriptors(init_bytes)
        .map_err(|e| PreviewDecodeError::InvalidMedia(format!("falha ao ler init.mp4: {e}")))?;
    let video = tracks.get(&TRACK_ID_VIDEO).ok_or_else(|| {
        PreviewDecodeError::InvalidMedia("init.mp4 não possui trilha de vídeo (track 1)".into())
    })?;

    let stsd = &video.stsd_box;
    // Caixa `stsd`: 8 bytes header + 4 bytes version/flags + 4 bytes entry_count = 16 bytes.
    if stsd.len() < 16 || &stsd[4..8] != b"stsd" {
        return Err(PreviewDecodeError::InvalidMedia(
            "caixa stsd inválida na trilha de vídeo".into(),
        ));
    }

    let mut pos = 16usize;
    while pos + 8 <= stsd.len() {
        let entry_size = u32::from_be_bytes([stsd[pos], stsd[pos + 1], stsd[pos + 2], stsd[pos + 3]])
            as usize;
        let entry_tag = &stsd[pos + 4..pos + 8];
        if entry_size < 8 || pos + entry_size > stsd.len() {
            break;
        }
        if entry_tag == b"avc1" || entry_tag == b"avc3" {
            let entry_body = &stsd[pos + 8..pos + entry_size];
            // VisualSampleEntry tem cabeçalho fixo de 78 bytes antes das sub-caixas (como `avcC`).
            if entry_body.len() > 78 {
                let mut child_pos = 78usize;
                while child_pos + 8 <= entry_body.len() {
                    let c_size = u32::from_be_bytes([
                        entry_body[child_pos],
                        entry_body[child_pos + 1],
                        entry_body[child_pos + 2],
                        entry_body[child_pos + 3],
                    ]) as usize;
                    let c_tag = &entry_body[child_pos + 4..child_pos + 8];
                    if c_size < 8 || child_pos + c_size > entry_body.len() {
                        break;
                    }
                    if c_tag == b"avcC" {
                        let avcc_body = &entry_body[child_pos + 8..child_pos + c_size];
                        return parse_avcc_record(avcc_body, video.width, video.height);
                    }
                    child_pos += c_size;
                }
            }
        }
        pos += entry_size;
    }

    Err(PreviewDecodeError::InvalidMedia(
        "caixa avcC não encontrada no stsd de vídeo do init.mp4".into(),
    ))
}

fn parse_avcc_record(
    body: &[u8],
    width: u32,
    height: u32,
) -> Result<AvcDecoderConfig, PreviewDecodeError> {
    if body.len() < 7 {
        return Err(PreviewDecodeError::InvalidMedia(
            "caixa avcC truncada".into(),
        ));
    }
    let length_size = ((body[4] & 0x03) as usize) + 1;
    let num_sps = (body[5] & 0x1F) as usize;
    let mut pos = 6usize;

    let mut sps = Vec::new();
    for _ in 0..num_sps {
        if pos + 2 > body.len() {
            return Err(PreviewDecodeError::InvalidMedia(
                "SPS truncado na caixa avcC".into(),
            ));
        }
        let len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2;
        if pos + len > body.len() {
            return Err(PreviewDecodeError::InvalidMedia(
                "payload de SPS fora dos limites na caixa avcC".into(),
            ));
        }
        if sps.is_empty() && len > 0 {
            sps.extend_from_slice(&body[pos..pos + len]);
        }
        pos += len;
    }

    if pos >= body.len() {
        return Err(PreviewDecodeError::InvalidMedia(
            "contagem de PPS ausente na caixa avcC".into(),
        ));
    }
    let num_pps = body[pos] as usize;
    pos += 1;

    let mut pps = Vec::new();
    for _ in 0..num_pps {
        if pos + 2 > body.len() {
            return Err(PreviewDecodeError::InvalidMedia(
                "PPS truncado na caixa avcC".into(),
            ));
        }
        let len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2;
        if pos + len > body.len() {
            return Err(PreviewDecodeError::InvalidMedia(
                "payload de PPS fora dos limites na caixa avcC".into(),
            ));
        }
        if pps.is_empty() && len > 0 {
            pps.extend_from_slice(&body[pos..pos + len]);
        }
        pos += len;
    }

    if sps.is_empty() || pps.is_empty() {
        return Err(PreviewDecodeError::InvalidMedia(
            "avcC sem SPS ou PPS válidos".into(),
        ));
    }

    Ok(AvcDecoderConfig {
        sps,
        pps,
        length_size,
        width,
        height,
    })
}

/// Converte uma amostra H.264 em formato AVCC (prefixada por tamanho) para Annex-B (`00 00 00 01`),
/// opcionalmente prefixando `SPS` + `PPS` (necessário em keyframes IDR e logo após `Flush` no MFT).
pub fn avcc_sample_to_annex_b(
    sample_bytes: &[u8],
    length_size: usize,
    prepend_sps_pps: Option<(&[u8], &[u8])>,
) -> Vec<u8> {
    let mut nalus: Vec<&[u8]> = Vec::new();
    let mut has_sps = false;
    let mut has_pps = false;
    let len_bytes = length_size.clamp(1, 4);

    let mut pos = 0usize;
    while pos + len_bytes <= sample_bytes.len() {
        let mut nalu_len = 0usize;
        for i in 0..len_bytes {
            nalu_len = (nalu_len << 8) | usize::from(sample_bytes[pos + i]);
        }
        pos += len_bytes;
        if nalu_len == 0 || pos + nalu_len > sample_bytes.len() {
            break;
        }
        let nalu = &sample_bytes[pos..pos + nalu_len];
        let nal_type = nalu[0] & 0x1F;
        if nal_type == 7 {
            has_sps = true;
        } else if nal_type == 8 {
            has_pps = true;
        }
        nalus.push(nalu);
        pos += nalu_len;
    }

    let extra = match prepend_sps_pps {
        Some((sps, pps)) => sps.len() + pps.len() + 8,
        None => 0,
    };
    let mut out = Vec::with_capacity(sample_bytes.len() + extra + nalus.len() * 4);

    if let Some((sps, pps)) = prepend_sps_pps {
        if !has_sps && !sps.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(sps);
        }
        if !has_pps && !pps.is_empty() {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(pps);
        }
    }

    for nalu in nalus {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nalu);
    }

    out
}

/// Converte buffer NV12 (BT.709 limited-range) para RGBA8 com downscale proporcional
/// limitado a `(max_w, max_h)`, escrevendo diretamente no buffer reciclável `dst` (ping-pong)
/// sem realocações por quadro após o primeiro dimensionamento.
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_rgba_scaled_into(
    nv12: &[u8],
    coded_w: u32,
    coded_h: u32,
    visible_w: u32,
    visible_h: u32,
    stride: usize,
    max_w: u32,
    max_h: u32,
    dst: &mut Vec<u8>,
) -> Result<(u32, u32), PreviewDecodeError> {
    if coded_w == 0 || coded_h == 0 || visible_w == 0 || visible_h == 0 {
        return Err(PreviewDecodeError::DecodeFailed(
            "dimensões NV12 inválidas (zero)".into(),
        ));
    }

    let vis_w = visible_w.min(coded_w);
    let vis_h = visible_h.min(coded_h);
    let effective_stride = stride.max(coded_w as usize);

    // Calcula offset do plano UV (normalmente `stride * coded_h`; fallback para `stride * vis_h`
    // caso o MFT entregue buffer compacto sem padding vertical de macrobloco).
    let uv_offset_coded = effective_stride.saturating_mul(coded_h as usize);
    let uv_rows_vis = (vis_h as usize).div_ceil(2);
    let uv_offset = if uv_offset_coded.saturating_add(uv_rows_vis.saturating_mul(effective_stride))
        <= nv12.len()
    {
        uv_offset_coded
    } else {
        let uv_offset_vis = effective_stride.saturating_mul(vis_h as usize);
        if uv_offset_vis.saturating_add(uv_rows_vis.saturating_mul(effective_stride)) <= nv12.len()
        {
            uv_offset_vis
        } else {
            return Err(PreviewDecodeError::DecodeFailed(format!(
                "buffer NV12 menor que o esperado (len={}, stride={}, {}x{})",
                nv12.len(),
                effective_stride,
                coded_w,
                coded_h
            )));
        }
    };

    let (dst_w, dst_h) = compute_preview_target_size(vis_w, vis_h, max_w, max_h);
    let needed = (dst_w as usize) * (dst_h as usize) * 4;
    if dst.len() != needed {
        dst.resize(needed, 0);
    }

    let vis_w_u64 = u64::from(vis_w);
    let vis_h_u64 = u64::from(vis_h);
    let dst_w_u64 = u64::from(dst_w);
    let dst_h_u64 = u64::from(dst_h);

    for dy in 0..dst_h {
        let sy = ((u64::from(dy) * vis_h_u64) / dst_h_u64) as usize;
        let y_row_base = sy * effective_stride;
        let uv_row_base = uv_offset + (sy / 2) * effective_stride;
        let dst_row_base = (dy as usize) * (dst_w as usize) * 4;

        for dx in 0..dst_w {
            let sx = ((u64::from(dx) * vis_w_u64) / dst_w_u64) as usize;
            let y_val = i32::from(nv12[y_row_base + sx]);
            let uv_col = (sx & !1).min(effective_stride.saturating_sub(2));
            let u_val = i32::from(nv12[uv_row_base + uv_col]);
            let v_val = i32::from(nv12[uv_row_base + uv_col + 1]);

            // BT.709 limited-range (Y: 16..235, UV: 16..240) em aritmética inteira fixa (x256).
            let c = (y_val - 16).max(0);
            let d = u_val - 128;
            let e = v_val - 128;

            let r = ((298 * c + 459 * e + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 55 * d - 136 * e + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 541 * d + 128) >> 8).clamp(0, 255) as u8;

            let out_idx = dst_row_base + (dx as usize) * 4;
            dst[out_idx] = r;
            dst[out_idx + 1] = g;
            dst[out_idx + 2] = b;
            dst[out_idx + 3] = 255;
        }
    }

    Ok((dst_w, dst_h))
}

/// Converte buffer NV12 (BT.709 limited-range) para RGBA8 com downscale proporcional
/// limitado a `(max_w, max_h)` alocando um novo `Vec<u8>`.
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_rgba_scaled(
    nv12: &[u8],
    coded_w: u32,
    coded_h: u32,
    visible_w: u32,
    visible_h: u32,
    stride: usize,
    max_w: u32,
    max_h: u32,
) -> Result<(u32, u32, Vec<u8>), PreviewDecodeError> {
    let mut rgba = Vec::new();
    let (dw, dh) = nv12_to_rgba_scaled_into(
        nv12,
        coded_w,
        coded_h,
        visible_w,
        visible_h,
        stride,
        max_w,
        max_h,
        &mut rgba,
    )?;
    Ok((dw, dh, rgba))
}

pub fn compute_preview_target_size(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = src_w.max(1);
    let sh = src_h.max(1);
    let mw = max_w.max(1);
    let mh = max_h.max(1);
    if sw <= mw && sh <= mh {
        return (sw, sh);
    }
    let scale_w = f64::from(mw) / f64::from(sw);
    let scale_h = f64::from(mh) / f64::from(sh);
    let scale = scale_w.min(scale_h);
    let dw = ((f64::from(sw) * scale).round() as u32).clamp(1, mw);
    let dh = ((f64::from(sh) * scale).round() as u32).clamp(1, mh);
    (dw, dh)
}

/// Controla o ritmo de conversão/upload de quadros do preview (máximo 30 fps) e descarta
/// conversão NV12->RGBA de quadros atrasados em relação ao relógio mestre durante o Play.
#[derive(Debug, Clone)]
pub struct PreviewFramePacer {
    min_frame_interval_ms: u64,
    lag_skip_threshold_ms: u64,
    last_emitted_pts_ms: Option<u64>,
}

impl Default for PreviewFramePacer {
    fn default() -> Self {
        Self::new(DEFAULT_PREVIEW_FRAME_INTERVAL_MS, 45)
    }
}

impl PreviewFramePacer {
    pub fn new(min_frame_interval_ms: u64, lag_skip_threshold_ms: u64) -> Self {
        Self {
            min_frame_interval_ms: min_frame_interval_ms.max(1),
            lag_skip_threshold_ms,
            last_emitted_pts_ms: None,
        }
    }

    pub fn reset(&mut self) {
        self.last_emitted_pts_ms = None;
    }

    /// Retorna `true` se o quadro deve passar por leitura NV12 + conversão RGBA e upload na GPU.
    /// Retorna `false` se o quadro exceder o teto de 30 fps ou estiver atrasado além do limiar
    /// (o MFT ainda decodifica a referência H.264 internamente, mas poupamos CPU/GPU no upload).
    pub fn should_convert_frame(&self, frame_pts_ms: u64, target_clock_ms: u64) -> bool {
        if frame_pts_ms.saturating_add(self.lag_skip_threshold_ms) < target_clock_ms {
            return false;
        }
        if let Some(last_pts) = self.last_emitted_pts_ms {
            if frame_pts_ms >= last_pts
                && frame_pts_ms.saturating_sub(last_pts) < self.min_frame_interval_ms
            {
                return false;
            }
        }
        true
    }

    pub fn mark_emitted(&mut self, frame_pts_ms: u64) {
        self.last_emitted_pts_ms = Some(frame_pts_ms);
    }

    pub fn last_emitted_pts_ms(&self) -> Option<u64> {
        self.last_emitted_pts_ms
    }
}

/// Estima a pegada em RAM de um `IndexedFragment` para aplicar teto estrito em bytes no LRU.
pub fn estimate_indexed_fragment_bytes(frag: &IndexedFragment) -> usize {
    let mut total = std::mem::size_of::<IndexedFragment>();
    for track in frag.tracks.values() {
        total = total
            .saturating_add(std::mem::size_of::<crate::media::IndexedTrackFragment>())
            .saturating_add(
                track
                    .samples
                    .len()
                    .saturating_mul(std::mem::size_of::<IndexedTrackSample>()),
            );
    }
    total.max(256)
}

/// Cache LRU com teto estrito em bytes e em quantidade de segmentos para índices `.m4s`.
#[derive(Debug)]
pub struct FragmentIndexCache {
    max_bytes: usize,
    max_entries: usize,
    current_bytes: usize,
    entries: BTreeMap<usize, (IndexedFragment, usize)>,
    lru: VecDeque<usize>,
}

impl FragmentIndexCache {
    pub fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(1024),
            max_entries: max_entries.max(1),
            current_bytes: 0,
            entries: BTreeMap::new(),
            lru: VecDeque::new(),
        }
    }

    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, seg_idx: usize) -> bool {
        self.entries.contains_key(&seg_idx)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru.clear();
        self.current_bytes = 0;
    }

    pub fn get(&mut self, seg_idx: usize) -> Option<&IndexedFragment> {
        if self.entries.contains_key(&seg_idx) {
            if let Some(pos) = self.lru.iter().position(|&k| k == seg_idx) {
                self.lru.remove(pos);
            }
            self.lru.push_back(seg_idx);
            self.entries.get(&seg_idx).map(|(frag, _)| frag)
        } else {
            None
        }
    }

    pub fn insert(&mut self, seg_idx: usize, frag: IndexedFragment) {
        let est = estimate_indexed_fragment_bytes(&frag);
        self.insert_with_estimated_bytes(seg_idx, frag, est);
    }

    pub fn insert_with_estimated_bytes(
        &mut self,
        seg_idx: usize,
        frag: IndexedFragment,
        size_bytes: usize,
    ) {
        if let Some((_, old_sz)) = self.entries.remove(&seg_idx) {
            self.current_bytes = self.current_bytes.saturating_sub(old_sz);
            if let Some(pos) = self.lru.iter().position(|&k| k == seg_idx) {
                self.lru.remove(pos);
            }
        }
        self.entries.insert(seg_idx, (frag, size_bytes));
        self.lru.push_back(seg_idx);
        self.current_bytes = self.current_bytes.saturating_add(size_bytes);

        while (self.current_bytes > self.max_bytes || self.entries.len() > self.max_entries)
            && self.entries.len() > 1
        {
            if let Some(evict_idx) = self.lru.pop_front() {
                if let Some((_, sz)) = self.entries.remove(&evict_idx) {
                    self.current_bytes = self.current_bytes.saturating_sub(sz);
                }
            } else {
                break;
            }
        }
    }
}

/// Cursor de leitura sequencial de amostras de vídeo dentro da sessão.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VideoSampleCursor {
    segment_idx: usize,
    sample_idx: usize,
    run_no: u32,
}

/// Leitor de vídeo da sessão: indexa headers `.m4s` sob demanda (LRU limitado em bytes),
/// localiza o IDR anterior para scrub instantâneo e decodifica via Media Foundation no Windows.
pub struct SessionVideoReader {
    layout: SessionMediaLayout,
    avcc: AvcDecoderConfig,
    fragment_cache: FragmentIndexCache,
    cursor: Option<VideoSampleCursor>,
    max_width: u32,
    max_height: u32,
    #[cfg(windows)]
    decoder: win_impl::MfH264PreviewDecoder,
}

impl SessionVideoReader {
    pub fn open(
        layout: SessionMediaLayout,
        max_width: u32,
        max_height: u32,
    ) -> Result<Self, PreviewDecodeError> {
        let init_bytes = fs::read(&layout.init_path)
            .map_err(|e| PreviewDecodeError::Io(format!("{}: {e}", layout.init_path.display())))?;
        let avcc = extract_avcc_from_init_mp4(&init_bytes)?;
        let width = if avcc.width > 0 { avcc.width } else { layout.width.max(320) };
        let height = if avcc.height > 0 { avcc.height } else { layout.height.max(180) };

        #[cfg(windows)]
        let decoder = win_impl::MfH264PreviewDecoder::new(width, height)?;

        #[cfg(not(windows))]
        let _ = (width, height);

        Ok(Self {
            layout,
            avcc,
            fragment_cache: FragmentIndexCache::new(DEFAULT_FRAGMENT_CACHE_MAX_BYTES, 12),
            cursor: None,
            max_width: max_width.max(160),
            max_height: max_height.max(90),
            #[cfg(windows)]
            decoder,
        })
    }

    pub fn session_id(&self) -> i64 {
        self.layout.session_id
    }

    pub fn layout(&self) -> &SessionMediaLayout {
        &self.layout
    }

    pub fn update_layout(&mut self, new_layout: SessionMediaLayout) {
        if new_layout.session_id != self.layout.session_id {
            return;
        }
        // Invalida apenas entradas se a quantidade/IDs dos segmentos mudou.
        let same_prefix = self
            .layout
            .segments
            .iter()
            .zip(new_layout.segments.iter())
            .all(|(a, b)| a.segment_id == b.segment_id);
        if !same_prefix {
            self.fragment_cache.clear();
            self.cursor = None;
        }
        self.layout = new_layout;
    }

    #[allow(dead_code)]
    fn load_indexed_fragment(
        &mut self,
        seg_idx: usize,
    ) -> Result<&IndexedFragment, PreviewDecodeError> {
        if !self.fragment_cache.contains(seg_idx) {
            let path = self
                .layout
                .segments
                .get(seg_idx)
                .ok_or_else(|| PreviewDecodeError::InvalidMedia("segmento fora do intervalo".into()))?
                .path
                .clone();
            let indexed = read_fragment_sample_index(&path, seg_idx)
                .map_err(|e| PreviewDecodeError::InvalidMedia(format!("falha ao indexar .m4s: {e}")))?;
            self.fragment_cache.insert(seg_idx, indexed);
        }
        self.fragment_cache
            .get(seg_idx)
            .ok_or_else(|| PreviewDecodeError::InvalidMedia("cache de fragmento ausente".into()))
    }

    #[allow(dead_code)]
    fn video_samples_of(&mut self, seg_idx: usize) -> Result<Vec<IndexedTrackSample>, PreviewDecodeError> {
        let frag = self.load_indexed_fragment(seg_idx)?;
        Ok(frag
            .tracks
            .get(&TRACK_ID_VIDEO)
            .map(|t| t.samples.clone())
            .unwrap_or_default())
    }

    #[allow(dead_code)]
    fn find_segment_for_ms(&self, target_ms: u64) -> Option<usize> {
        if self.layout.segments.is_empty() {
            return None;
        }
        if let Some(idx) = self
            .layout
            .segments
            .iter()
            .position(|s| target_ms >= s.start_ms && target_ms < s.end_ms)
        {
            return Some(idx);
        }
        // Se cair em uma pausa entre segmentos, prefere o último segmento antes ou o primeiro depois.
        if let Some(idx) = self
            .layout
            .segments
            .iter()
            .rposition(|s| s.start_ms <= target_ms)
        {
            return Some(idx);
        }
        Some(0)
    }

    #[allow(dead_code)]
    fn read_sample_payload(
        path: &Path,
        sample: &IndexedTrackSample,
    ) -> Result<Vec<u8>, PreviewDecodeError> {
        let mut file = File::open(path)
            .map_err(|e| PreviewDecodeError::Io(format!("{}: {e}", path.display())))?;
        file.seek(SeekFrom::Start(sample.file_offset))
            .map_err(|e| PreviewDecodeError::Io(e.to_string()))?;
        let mut buf = vec![0u8; sample.size as usize];
        file.read_exact(&mut buf)
            .map_err(|e| PreviewDecodeError::Io(e.to_string()))?;
        Ok(buf)
    }

    /// Decodifica o frame de vídeo mais próximo (<= ou primeiro >=) de `target_ms`,
    /// reutilizando diretamente o buffer RGBA fornecido (ping-pong sem realocação).
    #[cfg(windows)]
    pub fn decode_frame_at_into(
        &mut self,
        target_ms: u64,
        mut rgba_buf: Vec<u8>,
    ) -> Result<(Option<DecodedPreviewFrame>, Option<Vec<u8>>), PreviewDecodeError> {
        let Some(seg_idx) = self.find_segment_for_ms(target_ms) else {
            return Ok((None, Some(rgba_buf)));
        };
        let seg_run = self.layout.segments[seg_idx].run_no;
        let samples = self.video_samples_of(seg_idx)?;
        if samples.is_empty() {
            return Ok((None, Some(rgba_buf)));
        }

        // Localiza o índice alvo na lista de amostras deste segmento.
        let target_sample_idx = samples
            .iter()
            .rposition(|s| pts_90k_to_ms(s.pts_track) <= target_ms)
            .unwrap_or(0);

        // Localiza o IDR anterior ou igual a `target_sample_idx` neste segmento.
        let idr_idx = samples[..=target_sample_idx]
            .iter()
            .rposition(|s| s.is_sync)
            .unwrap_or(0);

        // Se o cursor já está neste mesmo segmento/run entre `idr_idx` e `target_sample_idx`,
        // avança incrementalmente sem dar Flush no MFT (scrub suave para frente!).
        let can_step_forward = self.cursor.is_some_and(|c| {
            c.segment_idx == seg_idx
                && c.run_no == seg_run
                && c.sample_idx >= idr_idx
                && c.sample_idx < target_sample_idx
                && (target_sample_idx - c.sample_idx) <= 45
        });

        let start_idx = if can_step_forward {
            self.cursor.map(|c| c.sample_idx + 1).unwrap_or(idr_idx)
        } else {
            self.decoder.flush();
            idr_idx
        };

        let seg_path = self.layout.segments[seg_idx].path.clone();
        let mut last_nv12: Option<win_impl::RawNv12Frame> = None;

        for idx in start_idx..=target_sample_idx {
            let sample = &samples[idx];
            let raw = Self::read_sample_payload(&seg_path, sample)?;
            let prepend = if idx == idr_idx || sample.is_sync {
                Some((self.avcc.sps.as_slice(), self.avcc.pps.as_slice()))
            } else {
                None
            };
            let annex_b = avcc_sample_to_annex_b(&raw, self.avcc.length_size, prepend);
            let pts_ms = pts_90k_to_ms(sample.pts_track);
            let dur_ms =
                ((u64::from(sample.duration) * 1_000) / (VIDEO_TIMESCALE_HZ as u64)).max(1);
            let capture_output = idx + 3 >= target_sample_idx;
            if let Some(frame) =
                self.decoder
                    .feed_and_pull_nv12(&annex_b, pts_ms, dur_ms, capture_output)?
            {
                last_nv12 = Some(frame);
            }
        }

        // Se o MFT ainda segurou o frame alvo em buffer interno (latência típica de 1-2 quadros),
        // alimenta até 4 quadros extras do mesmo segmento (ou drena) até emergir o quadro alvo.
        if last_nv12.is_none()
            || last_nv12
                .as_ref()
                .is_some_and(|f| f.pts_ms + 40 < pts_90k_to_ms(samples[target_sample_idx].pts_track))
        {
            let lookahead_end = (target_sample_idx + 4).min(samples.len().saturating_sub(1));
            for idx in (target_sample_idx + 1)..=lookahead_end {
                let sample = &samples[idx];
                let raw = Self::read_sample_payload(&seg_path, sample)?;
                let prepend = if sample.is_sync {
                    Some((self.avcc.sps.as_slice(), self.avcc.pps.as_slice()))
                } else {
                    None
                };
                let annex_b = avcc_sample_to_annex_b(&raw, self.avcc.length_size, prepend);
                let pts_ms = pts_90k_to_ms(sample.pts_track);
                let dur_ms =
                    ((u64::from(sample.duration) * 1_000) / (VIDEO_TIMESCALE_HZ as u64)).max(1);
                if let Some(frame) = self.decoder.feed_and_pull_nv12(&annex_b, pts_ms, dur_ms, true)?
                {
                    let target_pts = pts_90k_to_ms(samples[target_sample_idx].pts_track);
                    let f_pts = frame.pts_ms;
                    last_nv12 = Some(frame);
                    if f_pts >= target_pts {
                        break;
                    }
                }
            }
            if last_nv12.is_none() {
                if let Some(drained) = self.decoder.drain_latest_nv12()? {
                    last_nv12 = Some(drained);
                }
                // Após drain, o próximo passo deve recomeçar limpo de um IDR.
                self.cursor = None;
            } else {
                self.cursor = Some(VideoSampleCursor {
                    segment_idx: seg_idx,
                    sample_idx: lookahead_end,
                    run_no: seg_run,
                });
            }
        } else {
            self.cursor = Some(VideoSampleCursor {
                segment_idx: seg_idx,
                sample_idx: target_sample_idx,
                run_no: seg_run,
            });
        }

        let Some(nv12) = last_nv12 else {
            return Ok((None, Some(rgba_buf)));
        };
        let (dw, dh) = nv12_to_rgba_scaled_into(
            &nv12.data,
            nv12.coded_w,
            nv12.coded_h,
            nv12.visible_w,
            nv12.visible_h,
            nv12.stride,
            self.max_width,
            self.max_height,
            &mut rgba_buf,
        )?;

        Ok((
            Some(DecodedPreviewFrame {
                session_id: self.layout.session_id,
                pts_ms: nv12.pts_ms,
                width: dw,
                height: dh,
                rgba: rgba_buf,
            }),
            None,
        ))
    }

    #[cfg(not(windows))]
    pub fn decode_frame_at_into(
        &mut self,
        _target_ms: u64,
        _rgba_buf: Vec<u8>,
    ) -> Result<(Option<DecodedPreviewFrame>, Option<Vec<u8>>), PreviewDecodeError> {
        Err(PreviewDecodeError::UnsupportedPlatform)
    }

    /// Decodifica o frame de vídeo mais próximo (<= ou primeiro >=) de `target_ms`.
    pub fn decode_frame_at(
        &mut self,
        target_ms: u64,
    ) -> Result<Option<DecodedPreviewFrame>, PreviewDecodeError> {
        let (frame, _) = self.decode_frame_at_into(target_ms, Vec::new())?;
        Ok(frame)
    }

    /// Decodifica o próximo frame sequencial durante o Play, respeitando teto de 30 fps,
    /// pulando conversão NV12->RGBA de quadros atrasados em relação a `target_clock_ms`,
    /// atravessando fronteiras `.m4s` contínuas sem dar `Flush` no mesmo `run_no` e
    /// reutilizando `rgba_buf` (double-buffer ping-pong).
    #[cfg(windows)]
    pub fn decode_next_frame_paced(
        &mut self,
        stop_at_ms: u64,
        target_clock_ms: u64,
        pacer: &mut PreviewFramePacer,
        mut rgba_buf: Vec<u8>,
    ) -> Result<(Option<DecodedPreviewFrame>, Option<Vec<u8>>), PreviewDecodeError> {
        let Some(cur) = self.cursor else {
            return Ok((None, Some(rgba_buf)));
        };

        let mut seg_idx = cur.segment_idx;
        let mut cur_run = cur.run_no;
        let mut next_sample_idx = cur.sample_idx + 1;

        // Permite até 36 iterações para atravessar fronteiras `.m4s` e pular quadros excedentes
        // (ex.: 60 fps -> 30 fps ou catch-up de atraso) sem encerrar o Play prematuramente.
        for _ in 0..36 {
            if seg_idx >= self.layout.segments.len() {
                return Ok((None, Some(rgba_buf)));
            }
            let samples = self.video_samples_of(seg_idx)?;
            if next_sample_idx >= samples.len() {
                seg_idx += 1;
                next_sample_idx = 0;
                if seg_idx >= self.layout.segments.len() {
                    if let Some(drained) = self.decoder.drain_latest_nv12()? {
                        self.cursor = None;
                        let (dw, dh) = nv12_to_rgba_scaled_into(
                            &drained.data,
                            drained.coded_w,
                            drained.coded_h,
                            drained.visible_w,
                            drained.visible_h,
                            drained.stride,
                            self.max_width,
                            self.max_height,
                            &mut rgba_buf,
                        )?;
                        pacer.mark_emitted(drained.pts_ms);
                        return Ok((
                            Some(DecodedPreviewFrame {
                                session_id: self.layout.session_id,
                                pts_ms: drained.pts_ms,
                                width: dw,
                                height: dh,
                                rgba: rgba_buf,
                            }),
                            None,
                        ));
                    }
                    return Ok((None, Some(rgba_buf)));
                }
                let next_run = self.layout.segments[seg_idx].run_no;
                if next_run != cur_run {
                    self.decoder.flush();
                    cur_run = next_run;
                }
                continue;
            }

            let sample = &samples[next_sample_idx];
            let pts_ms = pts_90k_to_ms(sample.pts_track);
            if pts_ms > stop_at_ms {
                return Ok((None, Some(rgba_buf)));
            }

            let seg_path = self.layout.segments[seg_idx].path.clone();
            let seg_run = self.layout.segments[seg_idx].run_no;
            let raw = Self::read_sample_payload(&seg_path, sample)?;
            let prepend = if sample.is_sync || next_sample_idx == 0 {
                Some((self.avcc.sps.as_slice(), self.avcc.pps.as_slice()))
            } else {
                None
            };
            let annex_b = avcc_sample_to_annex_b(&raw, self.avcc.length_size, prepend);
            let dur_ms =
                ((u64::from(sample.duration) * 1_000) / (VIDEO_TIMESCALE_HZ as u64)).max(1);

            self.cursor = Some(VideoSampleCursor {
                segment_idx: seg_idx,
                sample_idx: next_sample_idx,
                run_no: seg_run,
            });
            next_sample_idx += 1;

            let near_end = pts_ms.saturating_add(40) >= stop_at_ms;
            let want_output = near_end || pacer.should_convert_frame(pts_ms, target_clock_ms);

            if let Some(nv12) =
                self.decoder
                    .feed_and_pull_nv12(&annex_b, pts_ms, dur_ms, want_output)?
            {
                if near_end || pacer.should_convert_frame(nv12.pts_ms, target_clock_ms) {
                    let (dw, dh) = nv12_to_rgba_scaled_into(
                        &nv12.data,
                        nv12.coded_w,
                        nv12.coded_h,
                        nv12.visible_w,
                        nv12.visible_h,
                        nv12.stride,
                        self.max_width,
                        self.max_height,
                        &mut rgba_buf,
                    )?;
                    pacer.mark_emitted(nv12.pts_ms);
                    return Ok((
                        Some(DecodedPreviewFrame {
                            session_id: self.layout.session_id,
                            pts_ms: nv12.pts_ms,
                            width: dw,
                            height: dh,
                            rgba: rgba_buf,
                        }),
                        None,
                    ));
                }
            }
        }

        Ok((None, Some(rgba_buf)))
    }

    #[cfg(not(windows))]
    pub fn decode_next_frame_paced(
        &mut self,
        _stop_at_ms: u64,
        _target_clock_ms: u64,
        _pacer: &mut PreviewFramePacer,
        _rgba_buf: Vec<u8>,
    ) -> Result<(Option<DecodedPreviewFrame>, Option<Vec<u8>>), PreviewDecodeError> {
        Err(PreviewDecodeError::UnsupportedPlatform)
    }

    /// Decodifica o próximo frame sequencial (wrapper simples sem pacing externo).
    pub fn decode_next_frame(
        &mut self,
        stop_at_ms: u64,
    ) -> Result<Option<DecodedPreviewFrame>, PreviewDecodeError> {
        let mut pacer = PreviewFramePacer::new(1, u64::MAX / 2);
        let (frame, _) = self.decode_next_frame_paced(stop_at_ms, 0, &mut pacer, Vec::new())?;
        Ok(frame)
    }
}

#[cfg(windows)]
mod win_impl {
    use super::PreviewDecodeError;
    use crate::logging::log;
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::ptr::null_mut;
    use windows::core::{Interface, GUID, HRESULT};
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFShutdown, MFStartup, MFTEnumEx,
        MFMediaType_Video, MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG,
        MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
        MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264, MFVideoFormat_NV12,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
        MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_VERSION,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
    };

    const HR_MF_E_TRANSFORM_NEED_MORE_INPUT: HRESULT = HRESULT(0xC00D_6D72_u32 as i32);
    const HR_MF_E_TRANSFORM_STREAM_CHANGE: HRESULT = HRESULT(0xC00D_6D61_u32 as i32);
    const HR_MF_E_NOTACCEPTING: HRESULT = HRESULT(0xC00D_36B5_u32 as i32);
    const MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG: u32 = 0x0000_0100;
    const MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG: u32 = 0x0000_0200;
    const MF_VIDEO_INTERLACE_PROGRESSIVE: u32 = 2;

    pub struct RawNv12Frame {
        pub pts_ms: u64,
        pub coded_w: u32,
        pub coded_h: u32,
        pub visible_w: u32,
        pub visible_h: u32,
        pub stride: usize,
        pub data: Vec<u8>,
    }

    struct ComMfScope {
        com_initialized: bool,
    }

    impl ComMfScope {
        fn startup() -> Result<Self, PreviewDecodeError> {
            let hr_com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // S_OK (0) ou S_FALSE (1) indicam que devemos chamar CoUninitialize; RPC_E_CHANGED_MODE não.
            let com_initialized = hr_com.0 == 0 || hr_com.0 == 1;
            if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
                let msg = format!(
                    "MFStartup (preview decoder) falhou: {err} (HRESULT=0x{:08X})",
                    err.code().0 as u32
                );
                log(&msg);
                if com_initialized {
                    unsafe { CoUninitialize() };
                }
                return Err(PreviewDecodeError::DecoderUnavailable(msg));
            }
            Ok(Self { com_initialized })
        }
    }

    impl Drop for ComMfScope {
        fn drop(&mut self) {
            unsafe {
                let _ = MFShutdown();
                if self.com_initialized {
                    CoUninitialize();
                }
            }
        }
    }

    pub struct MfH264PreviewDecoder {
        mft: IMFTransform,
        coded_w: u32,
        coded_h: u32,
        visible_w: u32,
        visible_h: u32,
        stride: usize,
        mft_provides_output_samples: bool,
        output_buffer_size: u32,
        // ÚLTIMO campo para liberar o MFT antes de MFShutdown/CoUninitialize.
        _scope: ComMfScope,
    }

    impl MfH264PreviewDecoder {
        pub fn new(width: u32, height: u32) -> Result<Self, PreviewDecodeError> {
            let scope = ComMfScope::startup()?;
            let activates = enumerate_h264_decoders();
            if activates.is_empty() {
                let msg = "nenhum MFT decodificador H.264 encontrado via MFTEnumEx".to_string();
                log(format!("Preview H.264: {msg}"));
                return Err(PreviewDecodeError::DecoderUnavailable(msg));
            }

            let mut last_err = String::new();
            for activate in activates {
                match Self::try_activate(&activate, width, height) {
                    Ok((mft, coded_w, coded_h, visible_w, visible_h, stride, provides, buf_sz)) => {
                        return Ok(Self {
                            mft,
                            coded_w,
                            coded_h,
                            visible_w,
                            visible_h,
                            stride,
                            mft_provides_output_samples: provides,
                            output_buffer_size: buf_sz,
                            _scope: scope,
                        });
                    }
                    Err(err) => {
                        last_err = err.to_string();
                    }
                }
            }

            log(format!(
                "Preview H.264: falha ao inicializar MFT decodificador ({last_err})"
            ));
            Err(PreviewDecodeError::DecoderUnavailable(last_err))
        }

        #[allow(clippy::type_complexity)]
        fn try_activate(
            activate: &IMFActivate,
            width: u32,
            height: u32,
        ) -> Result<(IMFTransform, u32, u32, u32, u32, usize, bool, u32), PreviewDecodeError> {
            let mft: IMFTransform = unsafe {
                activate.ActivateObject::<IMFTransform>().map_err(|e| {
                    PreviewDecodeError::DecoderUnavailable(format!(
                        "ActivateObject H.264 decoder falhou: {e} (0x{:08X})",
                        e.code().0 as u32
                    ))
                })?
            };

            let in_type = build_h264_input_media_type(width, height)?;
            unsafe {
                mft.SetInputType(0, &in_type, 0).map_err(|e| {
                    PreviewDecodeError::DecoderUnavailable(format!(
                        "SetInputType H.264 falhou: {e} (0x{:08X})",
                        e.code().0 as u32
                    ))
                })?;
            }

            let (coded_w, coded_h, visible_w, visible_h, stride) =
                negotiate_nv12_output_type(&mft, width, height)?;

            let out_info = unsafe {
                mft.GetOutputStreamInfo(0).map_err(|e| {
                    PreviewDecodeError::DecoderUnavailable(format!(
                        "GetOutputStreamInfo falhou: {e} (0x{:08X})",
                        e.code().0 as u32
                    ))
                })?
            };
            let provides = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG))
                != 0;
            let buf_sz = out_info.cbSize;

            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            Ok((mft, coded_w, coded_h, visible_w, visible_h, stride, provides, buf_sz))
        }

        pub fn flush(&mut self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
        }

        pub fn feed_and_pull_nv12(
            &mut self,
            annex_b: &[u8],
            pts_ms: u64,
            duration_ms: u64,
            capture_output: bool,
        ) -> Result<Option<RawNv12Frame>, PreviewDecodeError> {
            let sample = build_input_sample(annex_b, pts_ms, duration_ms)?;
            let mut latest: Option<RawNv12Frame> = None;

            let mut fed = false;
            for _ in 0..8 {
                let res = unsafe { self.mft.ProcessInput(0, &sample, 0) };
                match res {
                    Ok(()) => {
                        fed = true;
                        break;
                    }
                    Err(err) if err.code() == HR_MF_E_NOTACCEPTING => {
                        if let Some(frame) = self.pull_all_available(capture_output)? {
                            latest = Some(frame);
                        }
                    }
                    Err(err) => {
                        let msg = format!(
                            "ProcessInput H.264 decoder falhou: {err} (0x{:08X})",
                            err.code().0 as u32
                        );
                        log(format!("Preview H.264: {msg}"));
                        return Err(PreviewDecodeError::DecodeFailed(msg));
                    }
                }
            }

            if !fed {
                return Err(PreviewDecodeError::DecodeFailed(
                    "decodificador H.264 permaneceu em MF_E_NOTACCEPTING".into(),
                ));
            }

            if let Some(frame) = self.pull_all_available(capture_output)? {
                latest = Some(frame);
            }

            Ok(latest)
        }

        pub fn drain_latest_nv12(&mut self) -> Result<Option<RawNv12Frame>, PreviewDecodeError> {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
            self.pull_all_available(true)
        }

        fn pull_all_available(
            &mut self,
            capture_output: bool,
        ) -> Result<Option<RawNv12Frame>, PreviewDecodeError> {
            let mut latest: Option<RawNv12Frame> = None;
            for _ in 0..16 {
                match self.pull_one_output(capture_output)? {
                    PullState::Got(maybe_frame) => {
                        if let Some(f) = maybe_frame {
                            latest = Some(f);
                        }
                    }
                    PullState::NeedMoreInput => break,
                    PullState::StreamChange => {
                        let (cw, ch, vw, vh, stride) =
                            negotiate_nv12_output_type(&self.mft, self.visible_w, self.visible_h)?;
                        self.coded_w = cw;
                        self.coded_h = ch;
                        self.visible_w = vw;
                        self.visible_h = vh;
                        self.stride = stride;
                        if let Ok(out_info) = unsafe { self.mft.GetOutputStreamInfo(0) } {
                            self.mft_provides_output_samples = (out_info.dwFlags
                                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG
                                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG))
                                != 0;
                            self.output_buffer_size = out_info.cbSize;
                        }
                    }
                }
            }
            Ok(latest)
        }

        fn pull_one_output(
            &mut self,
            capture_output: bool,
        ) -> Result<PullState, PreviewDecodeError> {
            let provided_sample: Option<IMFSample> = if self.mft_provides_output_samples {
                None
            } else {
                let sample = unsafe {
                    MFCreateSample().map_err(|e| {
                        PreviewDecodeError::DecodeFailed(format!("MFCreateSample (out): {e}"))
                    })?
                };
                let min_nv12 = self
                    .stride
                    .saturating_mul(self.coded_h as usize)
                    .saturating_mul(3)
                    / 2;
                let alloc = (self.output_buffer_size as usize).max(min_nv12).max(65_536) as u32;
                let buf = unsafe {
                    MFCreateMemoryBuffer(alloc).map_err(|e| {
                        PreviewDecodeError::DecodeFailed(format!("MFCreateMemoryBuffer (out): {e}"))
                    })?
                };
                unsafe {
                    sample.AddBuffer(&buf).map_err(|e| {
                        PreviewDecodeError::DecodeFailed(format!("AddBuffer (out): {e}"))
                    })?;
                }
                Some(sample)
            };

            let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status: u32 = 0;

            let res = unsafe { self.mft.ProcessOutput(0, &mut out_bufs, &mut status) };

            let sample_out =
                unsafe { ManuallyDrop::into_inner(std::ptr::read(&out_bufs[0].pSample)) };
            let _events_out =
                unsafe { ManuallyDrop::into_inner(std::ptr::read(&out_bufs[0].pEvents)) };

            match res {
                Ok(()) => {
                    if !capture_output {
                        return Ok(PullState::Got(None));
                    }
                    let Some(sample) = sample_out else {
                        return Ok(PullState::Got(None));
                    };
                    let pts_100ns = unsafe { sample.GetSampleTime().unwrap_or(0) }.max(0) as u64;
                    let pts_ms = pts_100ns / 10_000;
                    let buffer = unsafe {
                        sample.ConvertToContiguousBuffer().map_err(|e| {
                            PreviewDecodeError::DecodeFailed(format!(
                                "ConvertToContiguousBuffer falhou: {e} (0x{:08X})",
                                e.code().0 as u32
                            ))
                        })?
                    };
                    let mut ptr: *mut u8 = null_mut();
                    let mut len: u32 = 0;
                    let data = unsafe {
                        buffer
                            .Lock(&mut ptr, None, Some(&mut len as *mut u32))
                            .map_err(|e| {
                                PreviewDecodeError::DecodeFailed(format!(
                                    "IMFMediaBuffer::Lock (out) falhou: {e}"
                                ))
                            })?;
                        let bytes = if !ptr.is_null() && len > 0 {
                            std::slice::from_raw_parts(ptr, len as usize).to_vec()
                        } else {
                            Vec::new()
                        };
                        let _ = buffer.Unlock();
                        bytes
                    };
                    if data.is_empty() {
                        return Ok(PullState::Got(None));
                    }
                    Ok(PullState::Got(Some(RawNv12Frame {
                        pts_ms,
                        coded_w: self.coded_w,
                        coded_h: self.coded_h,
                        visible_w: self.visible_w,
                        visible_h: self.visible_h,
                        stride: self.stride,
                        data,
                    })))
                }
                Err(err) if err.code() == HR_MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    Ok(PullState::NeedMoreInput)
                }
                Err(err) if err.code() == HR_MF_E_TRANSFORM_STREAM_CHANGE => {
                    Ok(PullState::StreamChange)
                }
                Err(err) => {
                    let msg = format!(
                        "ProcessOutput H.264 decoder falhou: {err} (0x{:08X})",
                        err.code().0 as u32
                    );
                    log(format!("Preview H.264: {msg}"));
                    Err(PreviewDecodeError::DecodeFailed(msg))
                }
            }
        }
    }

    impl Drop for MfH264PreviewDecoder {
        fn drop(&mut self) {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
            if let Ok(shutdown) = self.mft.cast::<IMFShutdown>() {
                unsafe {
                    let _ = shutdown.Shutdown();
                }
            }
        }
    }

    enum PullState {
        Got(Option<RawNv12Frame>),
        NeedMoreInput,
        StreamChange,
    }

    fn mf_pack_u32_pair(high: u32, low: u32) -> u64 {
        (u64::from(high) << 32) | u64::from(low)
    }

    fn mf_unpack_u32_pair(packed: u64) -> (u32, u32) {
        ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
    }

    fn build_h264_input_media_type(
        width: u32,
        height: u32,
    ) -> Result<IMFMediaType, PreviewDecodeError> {
        let mt = unsafe {
            MFCreateMediaType().map_err(|e| {
                PreviewDecodeError::DecoderUnavailable(format!("MFCreateMediaType falhou: {e}"))
            })?
        };
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| PreviewDecodeError::DecoderUnavailable(e.to_string()))?;
            mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| PreviewDecodeError::DecoderUnavailable(e.to_string()))?;
            mt.SetUINT64(&MF_MT_FRAME_SIZE, mf_pack_u32_pair(width, height))
                .map_err(|e| PreviewDecodeError::DecoderUnavailable(e.to_string()))?;
            let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MF_VIDEO_INTERLACE_PROGRESSIVE);
        }
        Ok(mt)
    }

    fn negotiate_nv12_output_type(
        mft: &IMFTransform,
        fallback_w: u32,
        fallback_h: u32,
    ) -> Result<(u32, u32, u32, u32, usize), PreviewDecodeError> {
        let mut chosen: Option<IMFMediaType> = None;
        for idx in 0..32u32 {
            let Ok(candidate) = (unsafe { mft.GetOutputAvailableType(0, idx) }) else {
                break;
            };
            let subtype: GUID = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default() };
            if subtype == MFVideoFormat_NV12 {
                if unsafe { mft.SetOutputType(0, &candidate, 0) }.is_ok() {
                    chosen = Some(candidate);
                    break;
                }
            }
        }

        let mt = match chosen {
            Some(mt) => mt,
            None => {
                // Tenta construir manualmente um tipo NV12 caso GetOutputAvailableType não liste.
                let manual = unsafe {
                    MFCreateMediaType().map_err(|e| {
                        PreviewDecodeError::DecoderUnavailable(format!(
                            "MFCreateMediaType (NV12): {e}"
                        ))
                    })?
                };
                unsafe {
                    manual
                        .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                        .map_err(|e| PreviewDecodeError::DecoderUnavailable(e.to_string()))?;
                    manual
                        .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                        .map_err(|e| PreviewDecodeError::DecoderUnavailable(e.to_string()))?;
                    manual
                        .SetUINT64(&MF_MT_FRAME_SIZE, mf_pack_u32_pair(fallback_w, fallback_h))
                        .map_err(|e| PreviewDecodeError::DecoderUnavailable(e.to_string()))?;
                    mft.SetOutputType(0, &manual, 0).map_err(|e| {
                        PreviewDecodeError::DecoderUnavailable(format!(
                            "SetOutputType NV12 falhou: {e} (0x{:08X})",
                            e.code().0 as u32
                        ))
                    })?;
                }
                manual
            }
        };

        let active_mt = unsafe { mft.GetOutputCurrentType(0).unwrap_or(mt) };
        let (coded_w, coded_h) = unsafe { active_mt.GetUINT64(&MF_MT_FRAME_SIZE) }
            .map(mf_unpack_u32_pair)
            .unwrap_or((fallback_w, fallback_h));

        let mut visible_w = coded_w;
        let mut visible_h = coded_h;
        let mut aperture_blob = [0u8; 16];
        if unsafe { active_mt.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut aperture_blob, None) }
            .is_ok()
        {
            let aw = i32::from_le_bytes([
                aperture_blob[8],
                aperture_blob[9],
                aperture_blob[10],
                aperture_blob[11],
            ]);
            let ah = i32::from_le_bytes([
                aperture_blob[12],
                aperture_blob[13],
                aperture_blob[14],
                aperture_blob[15],
            ]);
            if aw > 0 && ah > 0 {
                visible_w = (aw as u32).min(coded_w);
                visible_h = (ah as u32).min(coded_h);
            }
        } else if fallback_w > 0 && fallback_h > 0 {
            visible_w = fallback_w.min(coded_w);
            visible_h = fallback_h.min(coded_h);
        }

        let stride_raw = unsafe { active_mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok() }
            .map(|v| (v as i32).unsigned_abs() as usize)
            .unwrap_or(coded_w as usize);
        let stride = stride_raw.max(coded_w as usize);

        Ok((coded_w, coded_h, visible_w, visible_h, stride))
    }

    fn build_input_sample(
        annex_b: &[u8],
        pts_ms: u64,
        duration_ms: u64,
    ) -> Result<IMFSample, PreviewDecodeError> {
        let buf: IMFMediaBuffer = unsafe {
            MFCreateMemoryBuffer(annex_b.len().max(1) as u32).map_err(|e| {
                PreviewDecodeError::DecodeFailed(format!("MFCreateMemoryBuffer (in): {e}"))
            })?
        };
        unsafe {
            let mut ptr: *mut u8 = null_mut();
            buf.Lock(&mut ptr, None, None).map_err(|e| {
                PreviewDecodeError::DecodeFailed(format!("IMFMediaBuffer::Lock (in): {e}"))
            })?;
            if !ptr.is_null() && !annex_b.is_empty() {
                std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
            }
            let _ = buf.Unlock();
            buf.SetCurrentLength(annex_b.len() as u32).map_err(|e| {
                PreviewDecodeError::DecodeFailed(format!("SetCurrentLength (in): {e}"))
            })?;
        }
        let sample: IMFSample = unsafe {
            MFCreateSample().map_err(|e| {
                PreviewDecodeError::DecodeFailed(format!("MFCreateSample (in): {e}"))
            })?
        };
        unsafe {
            sample.AddBuffer(&buf).map_err(|e| {
                PreviewDecodeError::DecodeFailed(format!("AddBuffer (in): {e}"))
            })?;
            let _ = sample.SetSampleTime((pts_ms.saturating_mul(10_000)) as i64);
            let _ = sample.SetSampleDuration((duration_ms.max(1).saturating_mul(10_000)) as i64);
        }
        Ok(sample)
    }

    fn enumerate_h264_decoders() -> Vec<IMFActivate> {
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let flags = MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        );
        let first = enumerate_decoder_mfts(flags, Some(&input_info), Some(&output_info));
        if !first.is_empty() {
            return first;
        }
        enumerate_decoder_mfts(flags, Some(&input_info), None)
    }

    fn enumerate_decoder_mfts(
        flags: MFT_ENUM_FLAG,
        input_type: Option<&MFT_REGISTER_TYPE_INFO>,
        output_type: Option<&MFT_REGISTER_TYPE_INFO>,
    ) -> Vec<IMFActivate> {
        let mut raw_array: *mut Option<IMFActivate> = null_mut();
        let mut count: u32 = 0;

        let res = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                flags,
                input_type.map(|t| t as *const MFT_REGISTER_TYPE_INFO),
                output_type.map(|t| t as *const MFT_REGISTER_TYPE_INFO),
                &mut raw_array,
                &mut count,
            )
        };

        if res.is_err() || raw_array.is_null() {
            return Vec::new();
        }

        let mut out = Vec::with_capacity(count as usize);
        unsafe {
            for i in 0..(count as usize) {
                if let Some(activate) = std::ptr::read(raw_array.add(i)) {
                    out.push(activate);
                }
            }
            CoTaskMemFree(Some(raw_array as *const c_void));
        }
        out
    }
}
