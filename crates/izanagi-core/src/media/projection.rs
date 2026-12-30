use crate::media::{
    wrap_box_32, FragmentPrivateMetadata, MediaError, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use std::collections::BTreeSet;
use std::io::{Cursor, Read, Seek, SeekFrom};

/// Limite máximo de tamanho de uma caixa `moof` aceita na projeção em runtime (4 MiB).
const MAX_PROJECTED_MOOF_BYTES: u64 = 4 * 1024 * 1024;
/// Limite máximo de uma caixa `uuid` privada inspecionada estruturalmente (4 KiB).
const MAX_UUID_BOX_BYTES: u64 = 4 * 1024;
/// Limite máximo padrão de um arquivo `init.mp4` (1 MiB).
pub const MAX_INIT_SEGMENT_BYTES: usize = 1024 * 1024;

/// Trilha selecionável pela projeção fMP4 de trilha única para o player MSE (Spec §5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectedTrackKind {
    /// Trilha 1 (vídeo H.264 AVC).
    Video,
    /// Trilha 5 (áudio Mix AAC-LC).
    MixAudio,
}

impl ProjectedTrackKind {
    pub const fn track_id(self) -> u32 {
        match self {
            Self::Video => TRACK_ID_VIDEO,
            Self::MixAudio => TRACK_ID_MIX_AUDIO,
        }
    }

    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Video => "video/mp4",
            Self::MixAudio => "audio/mp4",
        }
    }
}

/// Resultado da projeção em memória de um fragmento `.m4s` para uma única trilha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FragmentProjectionOutcome {
    /// Fragmento fMP4 (`moof` + `mdat`, sem `uuid`) pronto para entrega ao `SourceBuffer`.
    Projected(Vec<u8>),
    /// O fragmento é estruturalmente válido, mas não contém AU da trilha Mix (ID 5) -> `204 No Content`.
    TrackAbsent,
}

/// Contexto opcional de validação estrutural na projeção em runtime (sem SHA-256).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FragmentValidationContext<'a> {
    pub expected_session_id: Option<u64>,
    pub expected_seq: Option<u32>,
    pub expected_config_hash: Option<&'a [u8; 32]>,
    pub max_bytes: u64,
}

impl Default for FragmentValidationContext<'_> {
    fn default() -> Self {
        Self {
            expected_session_id: None,
            expected_seq: None,
            expected_config_hash: None,
            max_bytes: crate::store::MAX_FRAGMENT_BYTES,
        }
    }
}

/// Codecs reais extraídos dos descritores `avcC` e `esds` de um `init.mp4` (Spec §4.1 e §5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitCodecsInfo {
    /// String MIME RFC 6381 formada pelos 3 bytes reais do `avcC` (`avc1.PPCCLL`).
    pub video_codec: String,
    /// String MIME RFC 6381 formada pelo `objectTypeIndication` e AOT reais do `esds` (ex.: `mp4a.40.2`).
    pub audio_codec: String,
    pub width: u32,
    pub height: u32,
}

/// Resumo estrutural de um `init.mp4` projetado (1 trilha) para inspeção e testes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedInitSummary {
    pub has_ftyp: bool,
    pub next_track_id: u32,
    pub trak_ids: Vec<u32>,
    pub trex_ids: Vec<u32>,
    pub has_avcc: bool,
    pub has_esds: bool,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
}

/// Resumo estrutural de uma amostra no fragmento projetado (útil para comparação por hash nos testes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedSampleSlice {
    pub offset_in_fragment: usize,
    pub size: usize,
    pub duration: u32,
    pub flags: u32,
}

/// Resumo estrutural de um fragmento `.m4s` projetado (1 trilha, sem `uuid`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedFragmentSummary {
    pub sequence_number: u32,
    pub has_uuid_box: bool,
    pub traf_count: usize,
    pub track_id: u32,
    pub tfdt: u64,
    pub tfhd_flags: u32,
    pub trun_data_offset: i32,
    pub samples: Vec<ProjectedSampleSlice>,
}

/// Projeta um `init.mp4` de 5 trilhas em um `init.mp4` ISO BMFF válido contendo exclusivamente
/// a trilha solicitada (`1` = vídeo H.264 ou `5` = áudio Mix AAC), preservando `ftyp`, `mvhd`
/// (incluindo `next_track_id = 6`), o `trak` e o `trex` originais e recalculando os tamanhos
/// de `mvex` e `moov`. Não modifica o arquivo em disco nem o validador de 5 trilhas.
pub fn project_init_segment_single_track(
    init_bytes: &[u8],
    kind: ProjectedTrackKind,
) -> Result<Vec<u8>, MediaError> {
    if init_bytes.is_empty() || init_bytes.len() > MAX_INIT_SEGMENT_BYTES {
        return Err(MediaError::InvalidBox(
            "tamanho de init.mp4 fora dos limites permitidos".to_string(),
        ));
    }

    let target_id = kind.track_id();
    let mut ftyp_raw: Option<&[u8]> = None;
    let mut moov_body: Option<&[u8]> = None;

    let mut pos = 0usize;
    while pos < init_bytes.len() {
        let (tag, raw, body, next_pos) = read_box_checked(init_bytes, pos)?;
        pos = next_pos;
        if tag == *b"ftyp" {
            if ftyp_raw.is_some() {
                return Err(MediaError::InvalidBox(
                    "múltiplas caixas ftyp em init.mp4".to_string(),
                ));
            }
            ftyp_raw = Some(raw);
        } else if tag == *b"moov" {
            if moov_body.is_some() {
                return Err(MediaError::InvalidBox(
                    "múltiplas caixas moov em init.mp4".to_string(),
                ));
            }
            moov_body = Some(body);
        }
    }

    let ftyp_raw =
        ftyp_raw.ok_or_else(|| MediaError::InvalidBox("init.mp4 sem caixa ftyp".to_string()))?;
    let moov_body =
        moov_body.ok_or_else(|| MediaError::InvalidBox("init.mp4 sem caixa moov".to_string()))?;

    let mut mvhd_raw: Option<&[u8]> = None;
    let mut selected_trak_raw: Option<&[u8]> = None;
    let mut selected_trex_raw: Option<&[u8]> = None;
    let mut seen_trak_ids = BTreeSet::new();
    let mut seen_trex_ids = BTreeSet::new();

    let mut mpos = 0usize;
    while mpos < moov_body.len() {
        let (tag, raw, body, next_pos) = read_box_checked(moov_body, mpos)?;
        mpos = next_pos;
        if tag == *b"mvhd" {
            if mvhd_raw.is_some() {
                return Err(MediaError::InvalidBox(
                    "múltiplas caixas mvhd em init.mp4".to_string(),
                ));
            }
            let _ = parse_mvhd_next_track_id(body)?;
            mvhd_raw = Some(raw);
        } else if tag == *b"trak" {
            let info = inspect_trak_structural(body)?;
            if !seen_trak_ids.insert(info.track_id) {
                return Err(MediaError::InvalidBox(format!(
                    "trak duplicado em init.mp4 para track_id={}",
                    info.track_id
                )));
            }
            if info.track_id == target_id {
                match kind {
                    ProjectedTrackKind::Video if info.video_codec.is_none() => {
                        return Err(MediaError::InvalidBox(
                            "trak de vídeo sem descritor avc1/avcC válido".to_string(),
                        ));
                    }
                    ProjectedTrackKind::MixAudio if info.audio_codec.is_none() => {
                        return Err(MediaError::InvalidBox(
                            "trak Mix sem descritor mp4a/esds válido".to_string(),
                        ));
                    }
                    _ => {}
                }
                selected_trak_raw = Some(raw);
            }
        } else if tag == *b"mvex" {
            let mut vpos = 0usize;
            while vpos < body.len() {
                let (vtag, vraw, vbody, vnext) = read_box_checked(body, vpos)?;
                vpos = vnext;
                if vtag == *b"trex" {
                    if vbody.len() < 24 {
                        return Err(MediaError::InvalidBox("trex truncado em mvex".to_string()));
                    }
                    let tid = read_u32_be(&vbody[4..8]);
                    if !seen_trex_ids.insert(tid) {
                        return Err(MediaError::InvalidBox(format!(
                            "trex duplicado em init.mp4 para track_id={tid}"
                        )));
                    }
                    if tid == target_id {
                        selected_trex_raw = Some(vraw);
                    }
                }
            }
        }
    }

    let mvhd_raw =
        mvhd_raw.ok_or_else(|| MediaError::InvalidBox("init.mp4 sem caixa mvhd".to_string()))?;
    let selected_trak_raw = selected_trak_raw.ok_or_else(|| {
        MediaError::InvalidBox(format!(
            "init.mp4 não possui trilha {target_id} para projeção"
        ))
    })?;
    let selected_trex_raw = selected_trex_raw.ok_or_else(|| {
        MediaError::InvalidBox(format!(
            "init.mp4 não possui trex para trilha {target_id}"
        ))
    })?;

    let new_mvex = wrap_box_32(b"mvex", selected_trex_raw)?;
    let mut new_moov_body =
        Vec::with_capacity(mvhd_raw.len() + selected_trak_raw.len() + new_mvex.len());
    new_moov_body.extend_from_slice(mvhd_raw);
    new_moov_body.extend_from_slice(selected_trak_raw);
    new_moov_body.extend_from_slice(&new_mvex);
    let new_moov = wrap_box_32(b"moov", &new_moov_body)?;

    let mut out = Vec::with_capacity(ftyp_raw.len() + new_moov.len());
    out.extend_from_slice(ftyp_raw);
    out.extend_from_slice(&new_moov);
    Ok(out)
}

/// Extrai os codecs reais RFC 6381 (`avc1.PPCCLL` do `avcC` e `mp4a.XX.Y` do `esds`) e dimensões
/// da sessão a partir de um `init.mp4` sem fixar perfis/níveis sintéticos.
pub fn extract_init_codecs_info(init_bytes: &[u8]) -> Result<InitCodecsInfo, MediaError> {
    if init_bytes.is_empty() || init_bytes.len() > MAX_INIT_SEGMENT_BYTES {
        return Err(MediaError::InvalidBox(
            "tamanho de init.mp4 fora dos limites".to_string(),
        ));
    }

    let mut moov_body: Option<&[u8]> = None;
    let mut pos = 0usize;
    while pos < init_bytes.len() {
        let (tag, _, body, next_pos) = read_box_checked(init_bytes, pos)?;
        pos = next_pos;
        if tag == *b"moov" {
            moov_body = Some(body);
            break;
        }
    }
    let moov_body =
        moov_body.ok_or_else(|| MediaError::InvalidBox("init.mp4 sem caixa moov".to_string()))?;

    let mut video_codec: Option<String> = None;
    let mut audio_codec: Option<String> = None;
    let mut width: u32 = 0;
    let mut height: u32 = 0;

    let mut mpos = 0usize;
    while mpos < moov_body.len() {
        let (tag, _, body, next_pos) = read_box_checked(moov_body, mpos)?;
        mpos = next_pos;
        if tag == *b"trak" {
            let info = inspect_trak_structural(body)?;
            if info.track_id == TRACK_ID_VIDEO {
                video_codec = info.video_codec;
                width = info.width;
                height = info.height;
            } else if info.track_id == TRACK_ID_MIX_AUDIO {
                audio_codec = info.audio_codec;
            }
        }
    }

    Ok(InitCodecsInfo {
        video_codec: video_codec.ok_or_else(|| {
            MediaError::InvalidBox("avcC ausente na trilha de vídeo do init.mp4".to_string())
        })?,
        audio_codec: audio_codec.ok_or_else(|| {
            MediaError::InvalidBox("esds ausente na trilha Mix do init.mp4".to_string())
        })?,
        width,
        height,
    })
}

/// Projeta um fragmento `.m4s` em memória a partir de bytes já carregados (conveniência para testes).
pub fn project_fragment_single_track_bytes(
    fragment_bytes: &[u8],
    kind: ProjectedTrackKind,
    ctx: &FragmentValidationContext<'_>,
) -> Result<FragmentProjectionOutcome, MediaError> {
    let len = fragment_bytes.len() as u64;
    let mut cursor = Cursor::new(fragment_bytes);
    project_fragment_single_track_from_reader(&mut cursor, len, kind, ctx)
}

/// Projeta um fragmento `.m4s` de múltiplas trilhas para uma única trilha (`1` = vídeo ou `5` = Mix)
/// lendo **somente as regiões necessárias** do handle já aberto (`reader`), fazendo apenas validação
/// estrutural/bounds/IDs/configuração — **sem** chamar `parse_and_verify_fragment_m4s` e **sem**
/// recalcular SHA-256 (Spec §5.2).
pub fn project_fragment_single_track_from_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    kind: ProjectedTrackKind,
    ctx: &FragmentValidationContext<'_>,
) -> Result<FragmentProjectionOutcome, MediaError> {
    if file_len == 0 || file_len > ctx.max_bytes {
        return Err(MediaError::InvalidFragment(format!(
            "tamanho de fragmento fora dos limites permitidos: {file_len}"
        )));
    }

    // 1) Varre apenas os cabeçalhos das caixas de topo no handle (sem ler o mdat inteiro).
    let mut moof_loc: Option<(u64, usize, u64)> = None;
    let mut mdat_payload_range: Option<(u64, u64)> = None;
    let mut uuid_payload_loc: Option<(u64, usize)> = None;

    let mut offset: u64 = 0;
    while offset < file_len {
        let (tag, header_len, box_len) = read_box_header_from_reader(reader, offset, file_len)?;
        let box_end = offset.checked_add(box_len).ok_or(MediaError::Overflow)?;
        if box_end > file_len {
            return Err(MediaError::InvalidFragment(
                "caixa truncada em fragmento .m4s".to_string(),
            ));
        }
        let body_start = offset
            .checked_add(header_len as u64)
            .ok_or(MediaError::Overflow)?;
        let body_len = box_end.saturating_sub(body_start);

        if tag == *b"moof" {
            if moof_loc.is_some() {
                return Err(MediaError::InvalidFragment(
                    "múltiplas caixas moof no mesmo fragmento .m4s".to_string(),
                ));
            }
            if box_len > MAX_PROJECTED_MOOF_BYTES {
                return Err(MediaError::InvalidFragment(
                    "caixa moof excede limite estrutural".to_string(),
                ));
            }
            moof_loc = Some((offset, header_len, box_len));
        } else if tag == *b"mdat" {
            if mdat_payload_range.is_some() {
                return Err(MediaError::InvalidFragment(
                    "múltiplas caixas mdat no mesmo fragmento .m4s".to_string(),
                ));
            }
            mdat_payload_range = Some((body_start, box_end));
        } else if tag == *b"uuid" && body_len >= 16 && body_len <= MAX_UUID_BOX_BYTES {
            let mut ext_type = [0u8; 16];
            reader
                .seek(SeekFrom::Start(body_start))
                .map_err(|e| MediaError::Io(e.to_string()))?;
            reader
                .read_exact(&mut ext_type)
                .map_err(|e| MediaError::Io(e.to_string()))?;
            if ext_type == crate::IZANAGI_FRAGMENT_UUID {
                let payload_len = usize::try_from(body_len - 16).map_err(|_| MediaError::Overflow)?;
                uuid_payload_loc = Some((body_start + 16, payload_len));
            }
        }

        offset = box_end;
    }

    let (moof_start, moof_header_len, moof_total_len) = moof_loc
        .ok_or_else(|| MediaError::InvalidFragment("fragmento .m4s sem caixa moof".to_string()))?;
    let (mdat_data_start, mdat_data_end) = mdat_payload_range
        .ok_or_else(|| MediaError::InvalidFragment("fragmento .m4s sem caixa mdat".to_string()))?;

    // 2) Se houver caixa privada `uuid`, valida apenas campos estruturais (sessão/seq/config_hash),
    // sem recalcular SHA-256 no caminho quente.
    let mut uuid_seq: Option<u32> = None;
    if let Some((payload_start, payload_len)) = uuid_payload_loc {
        let mut uuid_payload = vec![0u8; payload_len];
        reader
            .seek(SeekFrom::Start(payload_start))
            .map_err(|e| MediaError::Io(e.to_string()))?;
        reader
            .read_exact(&mut uuid_payload)
            .map_err(|e| MediaError::Io(e.to_string()))?;
        let meta = FragmentPrivateMetadata::decode_payload(&uuid_payload)?;
        if let Some(exp_sid) = ctx.expected_session_id {
            if meta.session_id != exp_sid {
                return Err(MediaError::InvalidFragment(format!(
                    "session_id divergente no fragmento ({}, esperado {exp_sid})",
                    meta.session_id
                )));
            }
        }
        if let Some(exp_seq) = ctx.expected_seq {
            if meta.seq != exp_seq {
                return Err(MediaError::InvalidFragment(format!(
                    "seq divergente na caixa uuid ({}, esperado {exp_seq})",
                    meta.seq
                )));
            }
        }
        if let Some(exp_hash) = ctx.expected_config_hash {
            if &meta.config_hash_sha256 != exp_hash {
                return Err(MediaError::InvalidFragment(
                    "config_hash divergente entre fragmento e sessão".to_string(),
                ));
            }
        }
        uuid_seq = Some(meta.seq);
    }

    // 3) Lê apenas a caixa `moof` do mesmo handle já validado.
    let moof_len_usize = usize::try_from(moof_total_len).map_err(|_| MediaError::Overflow)?;
    let mut moof_raw = vec![0u8; moof_len_usize];
    reader
        .seek(SeekFrom::Start(moof_start))
        .map_err(|e| MediaError::Io(e.to_string()))?;
    reader
        .read_exact(&mut moof_raw)
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let moof_body = &moof_raw[moof_header_len..];

    // 4) Valida `mfhd` e todos os `traf` (IDs únicos, bounds no `mdat`, IDR no vídeo).
    let mut mfhd_raw: Option<&[u8]> = None;
    let mut mfhd_seq: Option<u32> = None;
    let mut seen_track_ids = BTreeSet::new();
    let mut video_ok = false;
    let mut selected_traf: Option<ParsedTrafForProjection<'_>> = None;
    let target_id = kind.track_id();

    let mut pos = 0usize;
    while pos < moof_body.len() {
        let (tag, raw, body, next_pos) = read_box_checked(moof_body, pos)?;
        pos = next_pos;
        if tag == *b"mfhd" {
            if mfhd_raw.is_some() {
                return Err(MediaError::InvalidBox(
                    "múltiplas caixas mfhd em moof".to_string(),
                ));
            }
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("mfhd truncado em moof".to_string()));
            }
            mfhd_seq = Some(read_u32_be(&body[4..8]));
            mfhd_raw = Some(raw);
        } else if tag == *b"traf" {
            let parsed =
                parse_traf_for_projection(body, moof_start, mdat_data_start, mdat_data_end)?;
            if !seen_track_ids.insert(parsed.track_id) {
                return Err(MediaError::InvalidFragment(format!(
                    "traf duplicado no mesmo moof para track_id={}",
                    parsed.track_id
                )));
            }
            if parsed.track_id == TRACK_ID_VIDEO {
                if parsed.sample_count == 0 || !parsed.first_sample_is_sync {
                    return Err(MediaError::InvalidFragment(
                        "trilha de vídeo no fragmento não começa em amostra IDR".to_string(),
                    ));
                }
                video_ok = true;
            }
            if parsed.track_id == target_id {
                selected_traf = Some(parsed);
            }
        }
    }

    let mfhd_raw =
        mfhd_raw.ok_or_else(|| MediaError::InvalidBox("moof sem caixa mfhd".to_string()))?;
    let seq = mfhd_seq.unwrap();
    if let Some(exp_seq) = ctx.expected_seq {
        if seq != exp_seq {
            return Err(MediaError::InvalidFragment(format!(
                "mfhd.sequence_number ({seq}) diverge da sequência esperada ({exp_seq})"
            )));
        }
    }
    if let Some(u_seq) = uuid_seq {
        if seq != u_seq {
            return Err(MediaError::InvalidFragment(format!(
                "mfhd.sequence_number ({seq}) diverge de uuid.seq ({u_seq})"
            )));
        }
    }
    if !video_ok {
        return Err(MediaError::InvalidFragment(
            "fragmento .m4s sem trilha de vídeo válida (ID 1)".to_string(),
        ));
    }

    let Some(target) = selected_traf else {
        return match kind {
            ProjectedTrackKind::MixAudio => Ok(FragmentProjectionOutcome::TrackAbsent),
            ProjectedTrackKind::Video => Err(MediaError::InvalidFragment(
                "trilha de vídeo ausente no fragmento".to_string(),
            )),
        };
    };

    if target.sample_count == 0 || target.total_payload_bytes == 0 {
        return match kind {
            ProjectedTrackKind::MixAudio => Ok(FragmentProjectionOutcome::TrackAbsent),
            ProjectedTrackKind::Video => Err(MediaError::InvalidFragment(
                "trilha de vídeo sem amostras".to_string(),
            )),
        };
    }

    if target.total_payload_bytes > ctx.max_bytes {
        return Err(MediaError::InvalidFragment(
            "payload da trilha selecionada excede o limite máximo".to_string(),
        ));
    }

    // 5) Lê do mesmo handle SOMENTE os bytes comprimidos da trilha selecionada.
    let payload_len =
        usize::try_from(target.total_payload_bytes).map_err(|_| MediaError::Overflow)?;
    let mut sample_payload = vec![0u8; payload_len];
    reader
        .seek(SeekFrom::Start(target.abs_data_start))
        .map_err(|e| MediaError::Io(e.to_string()))?;
    reader
        .read_exact(&mut sample_payload)
        .map_err(|e| MediaError::Io(e.to_string()))?;

    // 6) Remonta `moof(mfhd, traf)` em duas passagens preservando `tfhd`, `tfdt` original sem
    // reescrita, sequência, durações, tamanhos e flags, recalculando apenas `trun.data_offset`.
    let mdat_header_len: usize = if (payload_len as u64) + 8 <= u64::from(u32::MAX) {
        8
    } else {
        16
    };

    let moof_pass1 = build_single_track_moof(
        mfhd_raw,
        target.tfhd_raw,
        target.tfdt_raw,
        target.trun_raw,
        target.trun_data_offset_pos_in_raw,
        0,
    )?;
    let new_data_offset_usize = moof_pass1
        .len()
        .checked_add(mdat_header_len)
        .ok_or(MediaError::Overflow)?;
    let new_data_offset = i32::try_from(new_data_offset_usize).map_err(|_| MediaError::Overflow)?;

    let moof_final = build_single_track_moof(
        mfhd_raw,
        target.tfhd_raw,
        target.tfdt_raw,
        target.trun_raw,
        target.trun_data_offset_pos_in_raw,
        new_data_offset,
    )?;
    debug_assert_eq!(moof_final.len(), moof_pass1.len());

    let mdat_total_len = (mdat_header_len as u64)
        .checked_add(payload_len as u64)
        .ok_or(MediaError::Overflow)?;
    let total_out_len = moof_final
        .len()
        .checked_add(usize::try_from(mdat_total_len).map_err(|_| MediaError::Overflow)?)
        .ok_or(MediaError::Overflow)?;

    let mut out = Vec::with_capacity(total_out_len);
    out.extend_from_slice(&moof_final);
    if mdat_header_len == 8 {
        out.extend_from_slice(&(mdat_total_len as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
    } else {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&mdat_total_len.to_be_bytes());
    }
    out.extend_from_slice(&sample_payload);

    Ok(FragmentProjectionOutcome::Projected(out))
}

/// Inspeciona estruturalmente um `init.mp4` projetado de 1 trilha (usado nos testes de conformidade).
pub fn inspect_projected_init(bytes: &[u8]) -> Result<ProjectedInitSummary, MediaError> {
    let mut has_ftyp = false;
    let mut moov_body: Option<&[u8]> = None;

    let mut pos = 0usize;
    while pos < bytes.len() {
        let (tag, _, body, next_pos) = read_box_checked(bytes, pos)?;
        pos = next_pos;
        if tag == *b"ftyp" {
            has_ftyp = true;
        } else if tag == *b"moov" {
            moov_body = Some(body);
        }
    }
    let moov_body =
        moov_body.ok_or_else(|| MediaError::InvalidBox("init projetado sem moov".to_string()))?;

    let mut next_track_id = 0u32;
    let mut trak_ids = Vec::new();
    let mut trex_ids = Vec::new();
    let mut has_avcc = false;
    let mut has_esds = false;
    let mut video_codec = None;
    let mut audio_codec = None;

    let mut mpos = 0usize;
    while mpos < moov_body.len() {
        let (tag, _, body, next_pos) = read_box_checked(moov_body, mpos)?;
        mpos = next_pos;
        if tag == *b"mvhd" {
            next_track_id = parse_mvhd_next_track_id(body)?;
        } else if tag == *b"trak" {
            let info = inspect_trak_structural(body)?;
            trak_ids.push(info.track_id);
            if let Some(vc) = info.video_codec {
                has_avcc = true;
                video_codec = Some(vc);
            }
            if let Some(ac) = info.audio_codec {
                has_esds = true;
                audio_codec = Some(ac);
            }
        } else if tag == *b"mvex" {
            let mut vpos = 0usize;
            while vpos < body.len() {
                let (vtag, _, vbody, vnext) = read_box_checked(body, vpos)?;
                vpos = vnext;
                if vtag == *b"trex" && vbody.len() >= 8 {
                    trex_ids.push(read_u32_be(&vbody[4..8]));
                }
            }
        }
    }

    Ok(ProjectedInitSummary {
        has_ftyp,
        next_track_id,
        trak_ids,
        trex_ids,
        has_avcc,
        has_esds,
        video_codec,
        audio_codec,
    })
}

/// Inspeciona estruturalmente um fragmento `.m4s` projetado (1 `traf`, sem `uuid`, offsets exatos).
pub fn inspect_projected_fragment(bytes: &[u8]) -> Result<ProjectedFragmentSummary, MediaError> {
    let mut moof_start: usize = 0;
    let mut moof_body: Option<&[u8]> = None;
    let mut mdat_payload_range: Option<(usize, usize)> = None;
    let mut has_uuid_box = false;

    let mut pos = 0usize;
    while pos < bytes.len() {
        let (tag, raw, body, next_pos) = read_box_checked(bytes, pos)?;
        let header_len = raw.len() - body.len();
        if tag == *b"moof" {
            moof_start = pos;
            moof_body = Some(body);
        } else if tag == *b"mdat" {
            mdat_payload_range = Some((pos + header_len, next_pos));
        } else if tag == *b"uuid" {
            has_uuid_box = true;
        }
        pos = next_pos;
    }

    let moof_body = moof_body
        .ok_or_else(|| MediaError::InvalidFragment("fragmento projetado sem moof".to_string()))?;
    let (mdat_start, mdat_end) = mdat_payload_range
        .ok_or_else(|| MediaError::InvalidFragment("fragmento projetado sem mdat".to_string()))?;

    let mut sequence_number: Option<u32> = None;
    let mut traf_count = 0usize;
    let mut track_id: Option<u32> = None;
    let mut tfdt: Option<u64> = None;
    let mut tfhd_flags: u32 = 0;
    let mut trun_data_offset: i32 = 0;
    let mut samples = Vec::new();

    let mut mpos = 0usize;
    while mpos < moof_body.len() {
        let (tag, _, body, next_pos) = read_box_checked(moof_body, mpos)?;
        mpos = next_pos;
        if tag == *b"mfhd" && body.len() >= 8 {
            sequence_number = Some(read_u32_be(&body[4..8]));
        } else if tag == *b"traf" {
            traf_count += 1;
            let mut tpos = 0usize;
            while tpos < body.len() {
                let (ttag, _, tbody, tnext) = read_box_checked(body, tpos)?;
                tpos = tnext;
                if ttag == *b"tfhd" && tbody.len() >= 8 {
                    tfhd_flags = u32::from_be_bytes([0, tbody[1], tbody[2], tbody[3]]);
                    track_id = Some(read_u32_be(&tbody[4..8]));
                } else if ttag == *b"tfdt" && tbody.len() >= 8 {
                    tfdt = Some(if tbody[0] == 1 && tbody.len() >= 12 {
                        read_u64_be(&tbody[4..12])
                    } else {
                        u64::from(read_u32_be(&tbody[4..8]))
                    });
                } else if ttag == *b"trun" && tbody.len() >= 12 {
                    let flags = u32::from_be_bytes([0, tbody[1], tbody[2], tbody[3]]);
                    let count = read_u32_be(&tbody[4..8]);
                    let mut cur = 8usize;
                    if (flags & 0x000001) != 0 {
                        trun_data_offset = i32::from_be_bytes([
                            tbody[cur],
                            tbody[cur + 1],
                            tbody[cur + 2],
                            tbody[cur + 3],
                        ]);
                        cur += 4;
                    }
                    let first_flags = if (flags & 0x000004) != 0 {
                        let f = read_u32_be(&tbody[cur..cur + 4]);
                        cur += 4;
                        Some(f)
                    } else {
                        None
                    };
                    let has_dur = (flags & 0x000100) != 0;
                    let has_size = (flags & 0x000200) != 0;
                    let has_flags = (flags & 0x000400) != 0;
                    let has_cts = (flags & 0x000800) != 0;

                    let mut data_cursor = usize::try_from(
                        i128::from(moof_start as u64) + i128::from(trun_data_offset),
                    )
                    .map_err(|_| MediaError::Overflow)?;
                    for i in 0..count {
                        let dur = if has_dur {
                            let d = read_u32_be(&tbody[cur..cur + 4]);
                            cur += 4;
                            d
                        } else {
                            0
                        };
                        let sz = if has_size {
                            let s = read_u32_be(&tbody[cur..cur + 4]) as usize;
                            cur += 4;
                            s
                        } else {
                            0
                        };
                        let fl = if has_flags {
                            let f = read_u32_be(&tbody[cur..cur + 4]);
                            cur += 4;
                            f
                        } else if i == 0 {
                            first_flags.unwrap_or(0)
                        } else {
                            0
                        };
                        if has_cts {
                            cur += 4;
                        }
                        if data_cursor < mdat_start || data_cursor + sz > mdat_end {
                            return Err(MediaError::InvalidFragment(
                                "amostra projetada fora dos limites de mdat".to_string(),
                            ));
                        }
                        samples.push(ProjectedSampleSlice {
                            offset_in_fragment: data_cursor,
                            size: sz,
                            duration: dur,
                            flags: fl,
                        });
                        data_cursor += sz;
                    }
                }
            }
        }
    }

    Ok(ProjectedFragmentSummary {
        sequence_number: sequence_number
            .ok_or_else(|| MediaError::InvalidBox("fragmento projetado sem mfhd".to_string()))?,
        has_uuid_box,
        traf_count,
        track_id: track_id
            .ok_or_else(|| MediaError::InvalidBox("fragmento projetado sem tfhd".to_string()))?,
        tfdt: tfdt
            .ok_or_else(|| MediaError::InvalidBox("fragmento projetado sem tfdt".to_string()))?,
        tfhd_flags,
        trun_data_offset,
        samples,
    })
}

struct ParsedTrafForProjection<'a> {
    track_id: u32,
    tfhd_raw: &'a [u8],
    tfdt_raw: &'a [u8],
    trun_raw: &'a [u8],
    trun_data_offset_pos_in_raw: usize,
    abs_data_start: u64,
    total_payload_bytes: u64,
    sample_count: u32,
    first_sample_is_sync: bool,
}

fn build_single_track_moof(
    mfhd_raw: &[u8],
    tfhd_raw: &[u8],
    tfdt_raw: &[u8],
    trun_raw: &[u8],
    trun_data_offset_pos: usize,
    new_data_offset: i32,
) -> Result<Vec<u8>, MediaError> {
    let mut patched_trun = trun_raw.to_vec();
    if trun_data_offset_pos + 4 > patched_trun.len() {
        return Err(MediaError::InvalidBox(
            "posição de data_offset inválida em trun".to_string(),
        ));
    }
    patched_trun[trun_data_offset_pos..trun_data_offset_pos + 4]
        .copy_from_slice(&new_data_offset.to_be_bytes());

    let mut traf_body = Vec::with_capacity(tfhd_raw.len() + tfdt_raw.len() + patched_trun.len());
    traf_body.extend_from_slice(tfhd_raw);
    traf_body.extend_from_slice(tfdt_raw);
    traf_body.extend_from_slice(&patched_trun);
    let traf = wrap_box_32(b"traf", &traf_body)?;

    let mut moof_body = Vec::with_capacity(mfhd_raw.len() + traf.len());
    moof_body.extend_from_slice(mfhd_raw);
    moof_body.extend_from_slice(&traf);
    wrap_box_32(b"moof", &moof_body)
}

fn parse_traf_for_projection<'a>(
    traf_body: &'a [u8],
    moof_start: u64,
    mdat_data_start: u64,
    mdat_data_end: u64,
) -> Result<ParsedTrafForProjection<'a>, MediaError> {
    let mut track_id: Option<u32> = None;
    let mut tfhd_raw: Option<&'a [u8]> = None;
    let mut tfdt_raw: Option<&'a [u8]> = None;
    let mut trun_raw: Option<&'a [u8]> = None;
    let mut trun_data_offset_pos_in_raw: usize = 0;
    let mut abs_data_start: u64 = 0;
    let mut total_payload_bytes: u64 = 0;
    let mut sample_count: u32 = 0;
    let mut first_sample_is_sync = false;

    let mut pos = 0usize;
    while pos < traf_body.len() {
        let (tag, raw, body, next_pos) = read_box_checked(traf_body, pos)?;
        let header_len = raw.len() - body.len();
        pos = next_pos;

        if tag == *b"tfhd" {
            if tfhd_raw.is_some() {
                return Err(MediaError::InvalidBox("múltiplos tfhd no mesmo traf".to_string()));
            }
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("tfhd curto".to_string()));
            }
            let flags = u32::from_be_bytes([0, body[1], body[2], body[3]]);
            if (flags & 0x020000) == 0 {
                return Err(MediaError::InvalidFragment(
                    "tfhd sem flag default-base-is-moof (0x020000)".to_string(),
                ));
            }
            track_id = Some(read_u32_be(&body[4..8]));
            tfhd_raw = Some(raw);
        } else if tag == *b"tfdt" {
            if tfdt_raw.is_some() {
                return Err(MediaError::InvalidBox("múltiplos tfdt no mesmo traf".to_string()));
            }
            if body.len() < 8 || (body[0] == 1 && body.len() < 12) {
                return Err(MediaError::InvalidBox("tfdt truncado".to_string()));
            }
            tfdt_raw = Some(raw);
        } else if tag == *b"trun" {
            if trun_raw.is_some() {
                return Err(MediaError::InvalidFragment(
                    "múltiplos trun no mesmo traf não suportados".to_string(),
                ));
            }
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("trun curto".to_string()));
            }
            let flags = u32::from_be_bytes([0, body[1], body[2], body[3]]);
            let count = read_u32_be(&body[4..8]);
            let mut cur = 8usize;

            if (flags & 0x000001) == 0 {
                return Err(MediaError::InvalidFragment(
                    "trun sem data_offset explícito".to_string(),
                ));
            }
            if cur + 4 > body.len() {
                return Err(MediaError::InvalidBox(
                    "trun data_offset truncado".to_string(),
                ));
            }
            let data_offset_pos_in_body = cur;
            let trun_data_offset = i32::from_be_bytes([
                body[cur],
                body[cur + 1],
                body[cur + 2],
                body[cur + 3],
            ]);
            cur += 4;

            let first_flags_override = if (flags & 0x000004) != 0 {
                if cur + 4 > body.len() {
                    return Err(MediaError::InvalidBox(
                        "trun first_sample_flags truncado".to_string(),
                    ));
                }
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

            let entry_bytes = (usize::from(has_dur)
                + usize::from(has_size)
                + usize::from(has_flags)
                + usize::from(has_cts))
                * 4;
            let needed = (count as usize)
                .checked_mul(entry_bytes)
                .and_then(|n| cur.checked_add(n))
                .ok_or(MediaError::Overflow)?;
            if needed > body.len() {
                return Err(MediaError::InvalidBox(
                    "tabela de amostras do trun truncada".to_string(),
                ));
            }

            let mut trun_bytes: u64 = 0;
            for idx in 0..count {
                if has_dur {
                    cur += 4;
                }
                if has_size {
                    let sz = u64::from(read_u32_be(&body[cur..cur + 4]));
                    if sz == 0 {
                        return Err(MediaError::InvalidFragment(
                            "amostra de tamanho zero em trun".to_string(),
                        ));
                    }
                    trun_bytes = trun_bytes.checked_add(sz).ok_or(MediaError::Overflow)?;
                    cur += 4;
                }
                let sample_flags = if has_flags {
                    let f = read_u32_be(&body[cur..cur + 4]);
                    cur += 4;
                    Some(f)
                } else if idx == 0 {
                    first_flags_override
                } else {
                    None
                };
                if idx == 0 {
                    if let Some(f) = sample_flags {
                        first_sample_is_sync = (f & 0x0001_0000) == 0 && (f & 0x0200_0000) != 0;
                    }
                }
                if has_cts {
                    cur += 4;
                }
            }

            let abs_start_i128 = i128::from(moof_start)
                .checked_add(i128::from(trun_data_offset))
                .ok_or(MediaError::Overflow)?;
            let abs_end_i128 = abs_start_i128
                .checked_add(i128::from(trun_bytes))
                .ok_or(MediaError::Overflow)?;
            if abs_start_i128 < i128::from(mdat_data_start)
                || abs_end_i128 > i128::from(mdat_data_end)
            {
                return Err(MediaError::InvalidFragment(
                    "trun aponta para fora dos limites do mdat".to_string(),
                ));
            }

            abs_data_start = u64::try_from(abs_start_i128).map_err(|_| MediaError::Overflow)?;
            total_payload_bytes = trun_bytes;
            sample_count = count;
            trun_data_offset_pos_in_raw = header_len + data_offset_pos_in_body;
            trun_raw = Some(raw);
        }
    }

    Ok(ParsedTrafForProjection {
        track_id: track_id.ok_or_else(|| MediaError::InvalidBox("traf sem tfhd".to_string()))?,
        tfhd_raw: tfhd_raw.ok_or_else(|| MediaError::InvalidBox("traf sem tfhd".to_string()))?,
        tfdt_raw: tfdt_raw.ok_or_else(|| MediaError::InvalidBox("traf sem tfdt".to_string()))?,
        trun_raw: trun_raw.ok_or_else(|| MediaError::InvalidBox("traf sem trun".to_string()))?,
        trun_data_offset_pos_in_raw,
        abs_data_start,
        total_payload_bytes,
        sample_count,
        first_sample_is_sync,
    })
}

struct StructuralTrakInfo {
    track_id: u32,
    width: u32,
    height: u32,
    video_codec: Option<String>,
    audio_codec: Option<String>,
}

fn inspect_trak_structural(trak_body: &[u8]) -> Result<StructuralTrakInfo, MediaError> {
    let mut track_id = None;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut video_codec = None;
    let mut audio_codec = None;

    let mut pos = 0usize;
    while pos < trak_body.len() {
        let (tag, _, body, next_pos) = read_box_checked(trak_body, pos)?;
        pos = next_pos;
        if tag == *b"tkhd" && body.len() >= 16 {
            let tid_off = if body[0] == 1 { 20 } else { 12 };
            if body.len() >= tid_off + 4 {
                track_id = Some(read_u32_be(&body[tid_off..tid_off + 4]));
            }
        } else if tag == *b"mdia" {
            let mut mpos = 0usize;
            while mpos < body.len() {
                let (mtag, _, mbody, mnext) = read_box_checked(body, mpos)?;
                mpos = mnext;
                if mtag == *b"minf" {
                    let mut ipos = 0usize;
                    while ipos < mbody.len() {
                        let (itag, _, ibody, inext) = read_box_checked(mbody, ipos)?;
                        ipos = inext;
                        if itag == *b"stbl" {
                            let mut spos = 0usize;
                            while spos < ibody.len() {
                                let (stag, _, sbody, snext) = read_box_checked(ibody, spos)?;
                                spos = snext;
                                if stag == *b"stsd" && sbody.len() > 8 {
                                    let mut epos = 8usize;
                                    while epos < sbody.len() {
                                        let (etag, _, ebody, enext) =
                                            read_box_checked(sbody, epos)?;
                                        epos = enext;
                                        if etag == *b"avc1" && ebody.len() > 78 {
                                            width = u32::from(u16::from_be_bytes([
                                                ebody[24], ebody[25],
                                            ]));
                                            height = u32::from(u16::from_be_bytes([
                                                ebody[26], ebody[27],
                                            ]));
                                            let mut cpos = 78usize;
                                            while cpos < ebody.len() {
                                                let (ctag, _, cbody, cnext) =
                                                    read_box_checked(ebody, cpos)?;
                                                cpos = cnext;
                                                if ctag == *b"avcC" {
                                                    video_codec = Some(parse_avcc_codec_string(cbody)?);
                                                }
                                            }
                                        } else if etag == *b"mp4a" && ebody.len() > 28 {
                                            let mut cpos = 28usize;
                                            while cpos < ebody.len() {
                                                let (ctag, _, cbody, cnext) =
                                                    read_box_checked(ebody, cpos)?;
                                                cpos = cnext;
                                                if ctag == *b"esds" {
                                                    audio_codec = Some(parse_esds_codec_string(cbody)?);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let track_id = track_id
        .ok_or_else(|| MediaError::InvalidBox("trak sem tkhd válido em init.mp4".to_string()))?;
    Ok(StructuralTrakInfo {
        track_id,
        width,
        height,
        video_codec,
        audio_codec,
    })
}

fn parse_avcc_codec_string(avcc_body: &[u8]) -> Result<String, MediaError> {
    // AVCDecoderConfigurationRecord: [0]=version(1), [1]=profile, [2]=compat, [3]=level
    if avcc_body.len() < 4 || avcc_body[0] != 1 {
        return Err(MediaError::InvalidBox(
            "caixa avcC inválida ou truncada".to_string(),
        ));
    }
    Ok(format!(
        "avc1.{:02X}{:02X}{:02X}",
        avcc_body[1], avcc_body[2], avcc_body[3]
    ))
}

fn parse_esds_codec_string(esds_body: &[u8]) -> Result<String, MediaError> {
    // FullBox: 4 bytes version/flags, seguido de descritores MPEG-4 (tag 0x03 -> 0x04 -> 0x05).
    if esds_body.len() < 6 {
        return Err(MediaError::InvalidBox("esds truncado".to_string()));
    }
    let data = &esds_body[4..];
    let (es_tag, es_payload, _) = read_mp4_descriptor(data)?;
    if es_tag != 0x03 || es_payload.len() < 3 {
        return Err(MediaError::InvalidBox(
            "ES_Descriptor ausente ou curto em esds".to_string(),
        ));
    }
    let flags = es_payload[2];
    let mut cur = 3usize;
    if (flags & 0x80) != 0 {
        cur = cur.saturating_add(2);
    }
    if (flags & 0x40) != 0 {
        if cur >= es_payload.len() {
            return Err(MediaError::InvalidBox("esds URL truncada".to_string()));
        }
        let url_len = es_payload[cur] as usize;
        cur = cur.saturating_add(1 + url_len);
    }
    if (flags & 0x20) != 0 {
        cur = cur.saturating_add(2);
    }
    if cur >= es_payload.len() {
        return Err(MediaError::InvalidBox(
            "DecoderConfigDescriptor ausente em esds".to_string(),
        ));
    }

    let (dc_tag, dc_payload, _) = read_mp4_descriptor(&es_payload[cur..])?;
    if dc_tag != 0x04 || dc_payload.len() < 13 {
        return Err(MediaError::InvalidBox(
            "DecoderConfigDescriptor inválido em esds".to_string(),
        ));
    }
    let oti = dc_payload[0];
    let mut aot: u8 = 2; // AAC-LC fallback se DecoderSpecificInfo ausente
    if dc_payload.len() > 13 {
        if let Ok((dsi_tag, dsi_payload, _)) = read_mp4_descriptor(&dc_payload[13..]) {
            if dsi_tag == 0x05 && !dsi_payload.is_empty() {
                let first5 = dsi_payload[0] >> 3;
                if first5 == 31 && dsi_payload.len() >= 2 {
                    let ext = ((dsi_payload[0] & 0x07) << 3) | (dsi_payload[1] >> 5);
                    aot = 32u8.saturating_add(ext);
                } else if first5 > 0 {
                    aot = first5;
                }
            }
        }
    }
    Ok(format!("mp4a.{oti:02x}.{aot}"))
}

fn read_mp4_descriptor(data: &[u8]) -> Result<(u8, &[u8], usize), MediaError> {
    if data.len() < 2 {
        return Err(MediaError::InvalidBox("descritor MPEG-4 truncado".to_string()));
    }
    let tag = data[0];
    let mut pos = 1usize;
    let mut size: usize = 0;
    for _ in 0..4 {
        if pos >= data.len() {
            return Err(MediaError::InvalidBox(
                "tamanho de descritor MPEG-4 truncado".to_string(),
            ));
        }
        let b = data[pos];
        pos += 1;
        size = (size << 7) | usize::from(b & 0x7F);
        if (b & 0x80) == 0 {
            break;
        }
    }
    let end = pos.checked_add(size).ok_or(MediaError::Overflow)?;
    if end > data.len() {
        return Err(MediaError::InvalidBox(
            "payload de descritor MPEG-4 excede esds".to_string(),
        ));
    }
    Ok((tag, &data[pos..end], end))
}

fn parse_mvhd_next_track_id(body: &[u8]) -> Result<u32, MediaError> {
    if body.is_empty() {
        return Err(MediaError::InvalidBox("mvhd vazio".to_string()));
    }
    let off = if body[0] == 1 { 108 } else { 96 };
    if body.len() < off + 4 {
        return Err(MediaError::InvalidBox("mvhd truncado".to_string()));
    }
    Ok(read_u32_be(&body[off..off + 4]))
}

fn read_box_checked(data: &[u8], pos: usize) -> Result<([u8; 4], &[u8], &[u8], usize), MediaError> {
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
    } else if size32 == 0 {
        return Err(MediaError::InvalidBox(
            "caixa BMFF com tamanho zero não permitida".to_string(),
        ));
    } else {
        (8usize, size32 as usize)
    };
    if total_len < header_len {
        return Err(MediaError::InvalidBox(
            "tamanho de caixa BMFF menor que cabeçalho".to_string(),
        ));
    }
    let end = pos.checked_add(total_len).ok_or(MediaError::Overflow)?;
    if end > data.len() {
        return Err(MediaError::InvalidBox(
            "caixa BMFF truncada além do buffer".to_string(),
        ));
    }
    Ok((tag, &data[pos..end], &data[pos + header_len..end], end))
}

fn read_box_header_from_reader<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    file_len: u64,
) -> Result<([u8; 4], usize, u64), MediaError> {
    if offset.checked_add(8).ok_or(MediaError::Overflow)? > file_len {
        return Err(MediaError::InvalidFragment(
            "cabeçalho BMFF truncado no fim do arquivo".to_string(),
        ));
    }
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let mut hdr = [0u8; 8];
    reader
        .read_exact(&mut hdr)
        .map_err(|e| MediaError::Io(e.to_string()))?;
    let size32 = read_u32_be(&hdr[0..4]);
    let tag = [hdr[4], hdr[5], hdr[6], hdr[7]];
    if size32 == 1 {
        if offset.checked_add(16).ok_or(MediaError::Overflow)? > file_len {
            return Err(MediaError::InvalidFragment(
                "largesize BMFF truncado no fim do arquivo".to_string(),
            ));
        }
        let mut ext = [0u8; 8];
        reader
            .read_exact(&mut ext)
            .map_err(|e| MediaError::Io(e.to_string()))?;
        let size64 = read_u64_be(&ext);
        if size64 < 16 {
            return Err(MediaError::InvalidFragment(
                "largesize BMFF inválido (< 16)".to_string(),
            ));
        }
        Ok((tag, 16, size64))
    } else if size32 == 0 {
        Err(MediaError::InvalidFragment(
            "caixa BMFF sem tamanho explícito".to_string(),
        ))
    } else if size32 < 8 {
        Err(MediaError::InvalidFragment(
            "tamanho de caixa BMFF inválido (< 8)".to_string(),
        ))
    } else {
        Ok((tag, 8, u64::from(size32)))
    }
}

fn read_u32_be(s: &[u8]) -> u32 {
    u32::from_be_bytes([s[0], s[1], s[2], s[3]])
}

fn read_u64_be(s: &[u8]) -> u64 {
    u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
}
