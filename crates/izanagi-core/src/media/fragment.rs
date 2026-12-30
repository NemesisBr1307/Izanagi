use crate::engine::actor::BreakReason;
use crate::media::{
    sha256_hex, wrap_box_32, AudioTrimMap, MediaError, TrackAudioTrim, FRAGMENT_METADATA_VERSION,
    SAMPLE_FLAG_NON_SYNC, SAMPLE_FLAG_SYNC_IDR, SOURCE_MASK_MAX, TRACK_ID_DISCORD_AUDIO,
    TRACK_ID_GAME_AUDIO, TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use mp4_atom::{Decode, Encode, ExtendedType, FourCC, Header, Moof, ReadFrom, Uuid};
use sha2::{Digest, Sha256};
use std::io::Cursor;

const UUID_PAYLOAD_MAGIC: [u8; 4] = *b"IZG1";
/// Tamanho fixo do payload binário canônico v1 dentro da caixa privada `uuid` (168 bytes).
const UUID_PAYLOAD_V1_LEN: usize = 168;

/// Uma amostra comprimida (vídeo H.264 ou unidade AAC crua) a ser empacotada no fragmento `.m4s`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentSample {
    pub duration: u32,
    pub flags: u32,
    pub data: Vec<u8>,
}

impl FragmentSample {
    pub fn is_sync(&self) -> bool {
        (self.flags & 0x0001_0000) == 0 && (self.flags & 0x0200_0000) != 0
    }
}

/// Dados de uma trilha dentro de um fragmento fMP4 (`traf` + fatia de payloads em `mdat`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackFragmentData {
    pub track_id: u32,
    pub base_media_decode_time: u64,
    pub samples: Vec<FragmentSample>,
}

/// Campos de entrada para montar a caixa privada `uuid` do fragmento (seção 7.2).
/// Não contém dados pessoais nem eventos de voz, e é removida na exportação.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentMetadataInput {
    pub session_id: u64,
    pub seq: u32,
    pub run_no: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub break_reason: BreakReason,
    pub source_mask: u8,
    pub audio_trims: AudioTrimMap,
    pub config_hash_sha256: [u8; 32],
}

/// Metadados canônicos versionados gravados na caixa privada `uuid` de 16 bytes (`IZANAGI_FRAGMENT_UUID`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FragmentPrivateMetadata {
    pub version: u8,
    pub session_id: u64,
    pub seq: u32,
    pub run_no: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub break_reason: BreakReason,
    pub source_mask: u8,
    pub audio_trims: AudioTrimMap,
    pub config_hash_sha256: [u8; 32],
    /// SHA-256 das caixas de mídia (`moof` + `mdat`) concatenadas com os campos canônicos acima.
    pub media_boxes_sha256: [u8; 32],
}

impl FragmentPrivateMetadata {
    fn encode_canonical_header(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(UUID_PAYLOAD_V1_LEN - 32);
        out.extend_from_slice(&UUID_PAYLOAD_MAGIC); // 4
        out.push(self.version); // 1 -> 5
        out.push(break_reason_to_u8(self.break_reason)); // 1 -> 6
        out.push(self.source_mask); // 1 -> 7
        out.push(0); // reserved -> 8
        out.extend_from_slice(&self.session_id.to_be_bytes()); // 8 -> 16
        out.extend_from_slice(&self.seq.to_be_bytes()); // 4 -> 20
        out.extend_from_slice(&self.run_no.to_be_bytes()); // 4 -> 24
        out.extend_from_slice(&self.start_ms.to_be_bytes()); // 8 -> 32
        out.extend_from_slice(&self.end_ms.to_be_bytes()); // 8 -> 40
        out.extend_from_slice(&self.start_utc_ms.to_be_bytes()); // 8 -> 48
        out.extend_from_slice(&self.end_utc_ms.to_be_bytes()); // 8 -> 56
        for trim in [
            self.audio_trims.game,
            self.audio_trims.discord,
            self.audio_trims.mic,
            self.audio_trims.mix,
        ] {
            out.extend_from_slice(&trim.start_samples.to_be_bytes());
            out.extend_from_slice(&trim.end_samples.to_be_bytes());
        } // 32 -> 88
        out.extend_from_slice(&self.config_hash_sha256); // 32 -> 120
        // 16 bytes reservados zerados para alinhamento e futura compatibilidade -> 136
        out.extend_from_slice(&[0u8; 16]);
        out
    }

    pub fn encode_payload(&self) -> Vec<u8> {
        let mut out = self.encode_canonical_header();
        out.extend_from_slice(&self.media_boxes_sha256); // 32 -> 168
        debug_assert_eq!(out.len(), UUID_PAYLOAD_V1_LEN);
        out
    }

    pub fn decode_payload(bytes: &[u8]) -> Result<Self, MediaError> {
        if bytes.len() != UUID_PAYLOAD_V1_LEN {
            return Err(MediaError::InvalidMetadata(format!(
                "payload uuid v1 deve ter {UUID_PAYLOAD_V1_LEN} bytes, recebeu {}",
                bytes.len()
            )));
        }
        if bytes[0..4] != UUID_PAYLOAD_MAGIC {
            return Err(MediaError::InvalidMetadata(
                "magic inválido na caixa privada uuid".to_string(),
            ));
        }
        let version = bytes[4];
        if version != FRAGMENT_METADATA_VERSION {
            return Err(MediaError::InvalidMetadata(format!(
                "versão de metadados uuid não suportada: {version}"
            )));
        }
        let break_reason = u8_to_break_reason(bytes[5])?;
        let source_mask = bytes[6];
        if source_mask > SOURCE_MASK_MAX {
            return Err(MediaError::InvalidMetadata(format!(
                "source_mask inválido na caixa uuid: {source_mask}"
            )));
        }

        let session_id = read_u64_be(&bytes[8..16]);
        let seq = read_u32_be(&bytes[16..20]);
        let run_no = read_u32_be(&bytes[20..24]);
        let start_ms = read_u64_be(&bytes[24..32]);
        let end_ms = read_u64_be(&bytes[32..40]);
        let start_utc_ms = read_i64_be(&bytes[40..48]);
        let end_utc_ms = read_i64_be(&bytes[48..56]);

        if end_ms <= start_ms || end_utc_ms <= start_utc_ms {
            return Err(MediaError::InvalidMetadata(
                "intervalo inválido na caixa privada uuid".to_string(),
            ));
        }

        let audio_trims = AudioTrimMap {
            game: TrackAudioTrim {
                start_samples: read_u32_be(&bytes[56..60]),
                end_samples: read_u32_be(&bytes[60..64]),
            },
            discord: TrackAudioTrim {
                start_samples: read_u32_be(&bytes[64..68]),
                end_samples: read_u32_be(&bytes[68..72]),
            },
            mic: TrackAudioTrim {
                start_samples: read_u32_be(&bytes[72..76]),
                end_samples: read_u32_be(&bytes[76..80]),
            },
            mix: TrackAudioTrim {
                start_samples: read_u32_be(&bytes[80..84]),
                end_samples: read_u32_be(&bytes[84..88]),
            },
        };

        let mut config_hash_sha256 = [0u8; 32];
        config_hash_sha256.copy_from_slice(&bytes[88..120]);
        let mut media_boxes_sha256 = [0u8; 32];
        media_boxes_sha256.copy_from_slice(&bytes[136..168]);

        Ok(Self {
            version,
            session_id,
            seq,
            run_no,
            start_ms,
            end_ms,
            start_utc_ms,
            end_utc_ms,
            break_reason,
            source_mask,
            audio_trims,
            config_hash_sha256,
            media_boxes_sha256,
        })
    }
}

/// Resultado de um fragmento `.m4s` construído e pronto para persistência atômica.
#[derive(Debug, Clone)]
pub struct BuiltFragment {
    pub bytes: Vec<u8>,
    pub size_bytes: u64,
    pub file_sha256_hex: String,
    pub metadata: FragmentPrivateMetadata,
}

/// Resumo verificado de uma trilha extraída do `moof` de um fragmento `.m4s`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTrackFragment {
    pub track_id: u32,
    pub base_media_decode_time: u64,
    pub data_offset_from_moof: i32,
    pub sample_count: u32,
    pub total_payload_bytes: u64,
    pub first_sample_is_sync: bool,
}

/// Fragmento `.m4s` lido e integralmente verificado (BMFF + offsets + IDR + digest SHA-256).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedFragment {
    pub sequence_number: u32,
    pub tracks: Vec<ParsedTrackFragment>,
    pub metadata: FragmentPrivateMetadata,
    pub size_bytes: u64,
    pub file_sha256_hex: String,
}

/// Constrói um fragmento `.m4s` completo (`moof` + `mdat` + caixa privada `uuid` de 16 bytes)
/// validando primeira amostra IDR, offsets relativos ao `moof`, limites e digest SHA-256.
pub fn build_fragment_m4s(
    tracks: &[TrackFragmentData],
    meta_in: &FragmentMetadataInput,
) -> Result<BuiltFragment, MediaError> {
    if meta_in.end_ms <= meta_in.start_ms || meta_in.end_utc_ms <= meta_in.start_utc_ms {
        return Err(MediaError::InvalidFragment(
            "intervalo de fragmento deve ter fim estritamente maior que início".to_string(),
        ));
    }
    if meta_in.source_mask > SOURCE_MASK_MAX {
        return Err(MediaError::InvalidFragment(format!(
            "source_mask fora de 0..=7: {}",
            meta_in.source_mask
        )));
    }
    if tracks.is_empty() {
        return Err(MediaError::InvalidFragment(
            "fragmento sem trilhas".to_string(),
        ));
    }

    // Verifica que a trilha de vídeo existe e começa em IDR (seção 7.2 e 8).
    let video_track = tracks
        .iter()
        .find(|t| t.track_id == TRACK_ID_VIDEO)
        .ok_or_else(|| {
            MediaError::InvalidFragment("fragmento sem trilha de vídeo (track_id=1)".to_string())
        })?;
    let first_video = video_track.samples.first().ok_or_else(|| {
        MediaError::InvalidFragment("trilha de vídeo sem amostras no fragmento".to_string())
    })?;
    if !first_video.is_sync() {
        return Err(MediaError::InvalidFragment(
            "primeira amostra de vídeo do fragmento deve ser IDR".to_string(),
        ));
    }

    // Calcula payload total do mdat com aritmética verificada.
    let mut mdat_payload_len: usize = 0;
    let mut track_payload_offsets: Vec<usize> = Vec::with_capacity(tracks.len());
    for track in tracks {
        track_payload_offsets.push(mdat_payload_len);
        for sample in &track.samples {
            if sample.data.is_empty() {
                return Err(MediaError::InvalidFragment(format!(
                    "amostra vazia na trilha {}",
                    track.track_id
                )));
            }
            mdat_payload_len = mdat_payload_len
                .checked_add(sample.data.len())
                .ok_or(MediaError::Overflow)?;
        }
    }

    // 1ª passagem: monta moof com data_offset = 0 para conhecer seu tamanho exato.
    let placeholder_offsets = vec![0i32; tracks.len()];
    let moof_placeholder = build_moof_bytes(meta_in.seq, tracks, &placeholder_offsets)?;
    let moof_len = moof_placeholder.len();

    // Header de mdat (8 bytes se couber em u32, ou 16 bytes largesize se > u32::MAX).
    let mdat_header_len: usize = if (mdat_payload_len as u64) + 8 <= u64::from(u32::MAX) {
        8
    } else {
        16
    };

    // 2ª passagem: calcula data_offset exato relativo ao início do moof para cada trilha.
    let mut exact_offsets = Vec::with_capacity(tracks.len());
    for &rel_in_mdat in &track_payload_offsets {
        let abs_from_moof = moof_len
            .checked_add(mdat_header_len)
            .and_then(|v| v.checked_add(rel_in_mdat))
            .ok_or(MediaError::Overflow)?;
        let offset_i32 = i32::try_from(abs_from_moof).map_err(|_| MediaError::Overflow)?;
        exact_offsets.push(offset_i32);
    }

    let moof_bytes = build_moof_bytes(meta_in.seq, tracks, &exact_offsets)?;
    debug_assert_eq!(moof_bytes.len(), moof_len);

    // Valida sintaxe do moof com mp4-atom::Moof::decode.
    let mut moof_slice = moof_bytes.as_slice();
    Moof::decode(&mut moof_slice)
        .map_err(|e| MediaError::Mp4Atom(format!("Moof::decode: {e}")))?;
    if !moof_slice.is_empty() {
        return Err(MediaError::InvalidBox(
            "bytes residuais após decodar moof".to_string(),
        ));
    }

    // Monta mdat com payloads concatenados.
    let mdat_total_len = mdat_header_len
        .checked_add(mdat_payload_len)
        .ok_or(MediaError::Overflow)?;
    let mut mdat_bytes = Vec::with_capacity(mdat_total_len);
    if mdat_header_len == 8 {
        mdat_bytes.extend_from_slice(&(mdat_total_len as u32).to_be_bytes());
        mdat_bytes.extend_from_slice(b"mdat");
    } else {
        mdat_bytes.extend_from_slice(&1u32.to_be_bytes());
        mdat_bytes.extend_from_slice(b"mdat");
        mdat_bytes.extend_from_slice(&(mdat_total_len as u64).to_be_bytes());
    }
    for track in tracks {
        for sample in &track.samples {
            mdat_bytes.extend_from_slice(&sample.data);
        }
    }

    // Calcula digest SHA-256 sobre moof + mdat + campos canônicos da caixa uuid.
    let mut metadata = FragmentPrivateMetadata {
        version: FRAGMENT_METADATA_VERSION,
        session_id: meta_in.session_id,
        seq: meta_in.seq,
        run_no: meta_in.run_no,
        start_ms: meta_in.start_ms,
        end_ms: meta_in.end_ms,
        start_utc_ms: meta_in.start_utc_ms,
        end_utc_ms: meta_in.end_utc_ms,
        break_reason: meta_in.break_reason,
        source_mask: meta_in.source_mask,
        audio_trims: meta_in.audio_trims,
        config_hash_sha256: meta_in.config_hash_sha256,
        media_boxes_sha256: [0u8; 32],
    };
    let canonical_header = metadata.encode_canonical_header();
    metadata.media_boxes_sha256 =
        compute_media_boxes_digest(&moof_bytes, &mdat_bytes, &canonical_header);

    let uuid_atom = Uuid::Unknown(
        ExtendedType::new(&crate::IZANAGI_FRAGMENT_UUID),
        metadata.encode_payload(),
    );
    let mut uuid_bytes = Vec::new();
    uuid_atom
        .encode(&mut uuid_bytes)
        .map_err(|e| MediaError::Mp4Atom(format!("Uuid::encode: {e}")))?;

    let mut bytes = Vec::with_capacity(moof_bytes.len() + mdat_bytes.len() + uuid_bytes.len());
    bytes.extend_from_slice(&moof_bytes);
    bytes.extend_from_slice(&mdat_bytes);
    bytes.extend_from_slice(&uuid_bytes);

    let size_bytes = bytes.len() as u64;
    let file_sha256_hex = sha256_hex(&bytes);

    Ok(BuiltFragment {
        bytes,
        size_bytes,
        file_sha256_hex,
        metadata,
    })
}

/// Lê e verifica integralmente um arquivo `.m4s`: caixas `moof`/`mdat`/`uuid`, limites de offsets
/// no `mdat`, primeira amostra IDR no vídeo e digest SHA-256 da caixa privada `uuid`.
pub fn parse_and_verify_fragment_m4s(bytes: &[u8]) -> Result<VerifiedFragment, MediaError> {
    let mut offset = 0usize;
    let mut moof_raw: Option<&[u8]> = None;
    let mut moof_body: Option<&[u8]> = None;
    let mut moof_start: usize = 0;
    let mut mdat_raw: Option<&[u8]> = None;
    let mut mdat_payload_range: Option<(usize, usize)> = None;
    let mut metadata: Option<FragmentPrivateMetadata> = None;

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
            .ok_or(MediaError::Overflow)?;
        if offset + box_len > bytes.len() {
            return Err(MediaError::InvalidFragment(
                "caixa truncada em arquivo .m4s".to_string(),
            ));
        }

        let box_raw = &bytes[offset..offset + box_len];
        let box_body = &bytes[offset + header_len..offset + box_len];

        if header.kind == FourCC::new(b"moof") {
            if moof_raw.is_some() {
                return Err(MediaError::InvalidFragment(
                    "múltiplas caixas moof no mesmo fragmento .m4s".to_string(),
                ));
            }
            let mut s = box_raw;
            Moof::decode(&mut s)
                .map_err(|e| MediaError::Mp4Atom(format!("Moof::decode em .m4s: {e}")))?;
            moof_raw = Some(box_raw);
            moof_body = Some(box_body);
            moof_start = offset;
        } else if header.kind == FourCC::new(b"mdat") {
            if mdat_raw.is_some() {
                return Err(MediaError::InvalidFragment(
                    "múltiplas caixas mdat no mesmo fragmento .m4s".to_string(),
                ));
            }
            mdat_raw = Some(box_raw);
            mdat_payload_range = Some((offset + header_len, offset + box_len));
        } else if header.kind == FourCC::new(b"uuid") {
            let mut s = box_raw;
            let uuid_atom = Uuid::decode(&mut s)
                .map_err(|e| MediaError::Mp4Atom(format!("Uuid::decode em .m4s: {e}")))?;
            if let Uuid::Unknown(ext_type, payload) = uuid_atom {
                if ext_type == ExtendedType::new(&crate::IZANAGI_FRAGMENT_UUID) {
                    metadata = Some(FragmentPrivateMetadata::decode_payload(&payload)?);
                }
            }
        }

        offset += box_len;
    }

    let moof_raw = moof_raw
        .ok_or_else(|| MediaError::InvalidFragment("fragmento .m4s sem caixa moof".to_string()))?;
    let moof_body = moof_body.unwrap();
    let mdat_raw = mdat_raw
        .ok_or_else(|| MediaError::InvalidFragment("fragmento .m4s sem caixa mdat".to_string()))?;
    let (mdat_data_start, mdat_data_end) = mdat_payload_range.unwrap();
    let metadata = metadata.ok_or_else(|| {
        MediaError::InvalidFragment("fragmento .m4s sem caixa privada uuid do Izanagi".to_string())
    })?;

    // Confere digest SHA-256 das caixas de mídia + campos canônicos.
    let expected_digest = compute_media_boxes_digest(
        moof_raw,
        mdat_raw,
        &metadata.encode_canonical_header(),
    );
    if expected_digest != metadata.media_boxes_sha256 {
        return Err(MediaError::DigestMismatch);
    }

    // Analisa mfhd e todos os trafs, validando limites de offsets dentro do mdat e IDR inicial.
    let (seq_no, tracks) = parse_moof_tracks(moof_body, moof_start, mdat_data_start, mdat_data_end)?;
    if seq_no != metadata.seq {
        return Err(MediaError::InvalidFragment(format!(
            "divergência entre mfhd.sequence_number ({seq_no}) e uuid.seq ({})",
            metadata.seq
        )));
    }

    let video = tracks
        .iter()
        .find(|t| t.track_id == TRACK_ID_VIDEO)
        .ok_or_else(|| {
            MediaError::InvalidFragment("moof sem trilha de vídeo (track_id=1)".to_string())
        })?;
    if video.sample_count == 0 || !video.first_sample_is_sync {
        return Err(MediaError::InvalidFragment(
            "primeira amostra de vídeo do fragmento não é IDR".to_string(),
        ));
    }

    Ok(VerifiedFragment {
        sequence_number: seq_no,
        tracks,
        metadata,
        size_bytes: bytes.len() as u64,
        file_sha256_hex: sha256_hex(bytes),
    })
}

/// Gera trilhas sintéticas válidas (1 vídeo AVC começando em IDR + 4 trilhas AAC)
/// com tamanho aproximado controlável para testes determinísticos de buffer circular e recuperação.
pub fn build_synthetic_fragment_tracks(
    base_video_pts_90k: u64,
    base_audio_pts_48k: u64,
    duration_ms: u64,
    target_video_payload_bytes: usize,
) -> Vec<TrackFragmentData> {
    let video_dur_90k = ((duration_ms as u128 * 90_000) / 1_000) as u32;
    let first_dur = video_dur_90k / 2;
    let second_dur = video_dur_90k.saturating_sub(first_dur).max(1);
    let idr_size = (target_video_payload_bytes / 2).max(64);
    let p_size = target_video_payload_bytes.saturating_sub(idr_size).max(32);

    // Payload sintético prefixado por tamanho 4-byte (NAL tipo 5 IDR e tipo 1 non-IDR).
    let mut idr_data = vec![0x55u8; idr_size];
    let nal_len = (idr_size - 4) as u32;
    idr_data[0..4].copy_from_slice(&nal_len.to_be_bytes());
    idr_data[4] = 0x65; // NAL unit type 5 (IDR)

    let mut p_data = vec![0x33u8; p_size];
    let p_nal_len = (p_size - 4) as u32;
    p_data[0..4].copy_from_slice(&p_nal_len.to_be_bytes());
    p_data[4] = 0x41; // NAL unit type 1 (non-IDR)

    let audio_frames = (((duration_ms as u128 * 48_000) / 1_000) / 1_024).max(1) as usize;
    let make_aac_track = |track_id: u32, fill: u8| TrackFragmentData {
        track_id,
        base_media_decode_time: base_audio_pts_48k,
        samples: (0..audio_frames)
            .map(|_| FragmentSample {
                duration: 1_024,
                flags: SAMPLE_FLAG_SYNC_IDR,
                data: vec![fill; 32],
            })
            .collect(),
    };

    vec![
        TrackFragmentData {
            track_id: TRACK_ID_VIDEO,
            base_media_decode_time: base_video_pts_90k,
            samples: vec![
                FragmentSample {
                    duration: first_dur.max(1),
                    flags: SAMPLE_FLAG_SYNC_IDR,
                    data: idr_data,
                },
                FragmentSample {
                    duration: second_dur,
                    flags: SAMPLE_FLAG_NON_SYNC,
                    data: p_data,
                },
            ],
        },
        make_aac_track(TRACK_ID_GAME_AUDIO, 0x11),
        make_aac_track(TRACK_ID_DISCORD_AUDIO, 0x22),
        make_aac_track(TRACK_ID_MIC_AUDIO, 0x33),
        make_aac_track(TRACK_ID_MIX_AUDIO, 0x44),
    ]
}

fn build_moof_bytes(
    seq: u32,
    tracks: &[TrackFragmentData],
    data_offsets: &[i32],
) -> Result<Vec<u8>, MediaError> {
    let mut mfhd_body = Vec::with_capacity(8);
    mfhd_body.extend_from_slice(&[0u8; 4]); // FullBox v0
    mfhd_body.extend_from_slice(&seq.to_be_bytes());
    let mfhd = wrap_box_32(b"mfhd", &mfhd_body)?;

    let mut moof_body = Vec::new();
    moof_body.extend_from_slice(&mfhd);

    for (track, &data_offset) in tracks.iter().zip(data_offsets.iter()) {
        // tfhd: FullBox v0, flags = 0x020000 (default-base-is-moof)
        let mut tfhd_body = Vec::with_capacity(8);
        tfhd_body.extend_from_slice(&[0x00, 0x02, 0x00, 0x00]);
        tfhd_body.extend_from_slice(&track.track_id.to_be_bytes());
        let tfhd = wrap_box_32(b"tfhd", &tfhd_body)?;

        // tfdt v1 (64-bit base_media_decode_time)
        let mut tfdt_body = Vec::with_capacity(12);
        tfdt_body.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]);
        tfdt_body.extend_from_slice(&track.base_media_decode_time.to_be_bytes());
        let tfdt = wrap_box_32(b"tfdt", &tfdt_body)?;

        // trun v0: flags = 0x000701 (data_offset + sample_duration + sample_size + sample_flags)
        let sample_count = u32::try_from(track.samples.len()).map_err(|_| MediaError::Overflow)?;
        let mut trun_body = Vec::with_capacity(12 + track.samples.len() * 12);
        trun_body.extend_from_slice(&[0x00, 0x00, 0x07, 0x01]);
        trun_body.extend_from_slice(&sample_count.to_be_bytes());
        trun_body.extend_from_slice(&data_offset.to_be_bytes());
        for sample in &track.samples {
            let size32 = u32::try_from(sample.data.len()).map_err(|_| MediaError::Overflow)?;
            trun_body.extend_from_slice(&sample.duration.to_be_bytes());
            trun_body.extend_from_slice(&size32.to_be_bytes());
            trun_body.extend_from_slice(&sample.flags.to_be_bytes());
        }
        let trun = wrap_box_32(b"trun", &trun_body)?;

        let mut traf_body = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
        traf_body.extend_from_slice(&tfhd);
        traf_body.extend_from_slice(&tfdt);
        traf_body.extend_from_slice(&trun);
        let traf = wrap_box_32(b"traf", &traf_body)?;
        moof_body.extend_from_slice(&traf);
    }

    wrap_box_32(b"moof", &moof_body)
}

fn parse_moof_tracks(
    moof_body: &[u8],
    moof_start: usize,
    mdat_data_start: usize,
    mdat_data_end: usize,
) -> Result<(u32, Vec<ParsedTrackFragment>), MediaError> {
    let mut seq_no: Option<u32> = None;
    let mut tracks = Vec::new();
    let mut pos = 0usize;

    while pos < moof_body.len() {
        let (tag, body, next_pos) = read_child_box(moof_body, pos)?;
        pos = next_pos;

        if tag == *b"mfhd" {
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("mfhd curto".to_string()));
            }
            seq_no = Some(read_u32_be(&body[4..8]));
        } else if tag == *b"traf" {
            let parsed = parse_traf(body, moof_start, mdat_data_start, mdat_data_end)?;
            tracks.push(parsed);
        }
    }

    let seq = seq_no.ok_or_else(|| MediaError::InvalidBox("moof sem mfhd".to_string()))?;
    Ok((seq, tracks))
}

fn parse_traf(
    traf_body: &[u8],
    moof_start: usize,
    mdat_data_start: usize,
    mdat_data_end: usize,
) -> Result<ParsedTrackFragment, MediaError> {
    let mut track_id: Option<u32> = None;
    let mut base_decode: Option<u64> = None;
    let mut data_offset: Option<i32> = None;
    let mut sample_count: u32 = 0;
    let mut total_payload_bytes: u64 = 0;
    let mut first_sample_is_sync = false;

    let mut pos = 0usize;
    while pos < traf_body.len() {
        let (tag, body, next_pos) = read_child_box(traf_body, pos)?;
        pos = next_pos;

        if tag == *b"tfhd" {
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("tfhd curto".to_string()));
            }
            track_id = Some(read_u32_be(&body[4..8]));
        } else if tag == *b"tfdt" {
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("tfdt curto".to_string()));
            }
            let version = body[0];
            if version == 1 {
                if body.len() < 12 {
                    return Err(MediaError::InvalidBox("tfdt v1 curto".to_string()));
                }
                base_decode = Some(read_u64_be(&body[4..12]));
            } else {
                base_decode = Some(u64::from(read_u32_be(&body[4..8])));
            }
        } else if tag == *b"trun" {
            if body.len() < 8 {
                return Err(MediaError::InvalidBox("trun curto".to_string()));
            }
            let flags = u32::from_be_bytes([0, body[1], body[2], body[3]]);
            let count = read_u32_be(&body[4..8]);
            let mut cur = 8usize;

            let trun_data_offset = if (flags & 0x000001) != 0 {
                if cur + 4 > body.len() {
                    return Err(MediaError::InvalidBox("trun data_offset truncado".to_string()));
                }
                let off = i32::from_be_bytes([body[cur], body[cur + 1], body[cur + 2], body[cur + 3]]);
                cur += 4;
                off
            } else {
                return Err(MediaError::InvalidFragment(
                    "trun sem data_offset explícito".to_string(),
                ));
            };

            let has_first_flags = (flags & 0x000004) != 0;
            let first_flags_override = if has_first_flags {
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

            let mut trun_bytes: u64 = 0;
            for idx in 0..count {
                if has_dur {
                    if cur + 4 > body.len() {
                        return Err(MediaError::InvalidBox("trun duration truncado".to_string()));
                    }
                    cur += 4;
                }
                if has_size {
                    if cur + 4 > body.len() {
                        return Err(MediaError::InvalidBox("trun size truncado".to_string()));
                    }
                    let sz = u64::from(read_u32_be(&body[cur..cur + 4]));
                    trun_bytes = trun_bytes.checked_add(sz).ok_or(MediaError::Overflow)?;
                    cur += 4;
                }
                let sample_flags = if has_flags {
                    if cur + 4 > body.len() {
                        return Err(MediaError::InvalidBox("trun flags truncado".to_string()));
                    }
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
                    if cur + 4 > body.len() {
                        return Err(MediaError::InvalidBox("trun cts truncado".to_string()));
                    }
                    cur += 4;
                }
            }

            // Valida com aritmética verificada que todos os bytes apontados ficam dentro do mdat.
            let abs_start = i128::from(moof_start as u64)
                .checked_add(i128::from(trun_data_offset))
                .ok_or(MediaError::Overflow)?;
            let abs_end = abs_start
                .checked_add(i128::from(trun_bytes))
                .ok_or(MediaError::Overflow)?;
            if abs_start < i128::from(mdat_data_start as u64)
                || abs_end > i128::from(mdat_data_end as u64)
            {
                return Err(MediaError::InvalidFragment(
                    "trun aponta para fora dos limites do mdat".to_string(),
                ));
            }

            data_offset = Some(trun_data_offset);
            sample_count = count;
            total_payload_bytes = trun_bytes;
        }
    }

    Ok(ParsedTrackFragment {
        track_id: track_id.ok_or_else(|| MediaError::InvalidBox("traf sem tfhd".to_string()))?,
        base_media_decode_time: base_decode
            .ok_or_else(|| MediaError::InvalidBox("traf sem tfdt".to_string()))?,
        data_offset_from_moof: data_offset
            .ok_or_else(|| MediaError::InvalidBox("traf sem trun".to_string()))?,
        sample_count,
        total_payload_bytes,
        first_sample_is_sync,
    })
}

fn read_child_box(data: &[u8], pos: usize) -> Result<([u8; 4], &[u8], usize), MediaError> {
    if pos + 8 > data.len() {
        return Err(MediaError::InvalidBox("cabeçalho BMFF truncado".to_string()));
    }
    let size32 = read_u32_be(&data[pos..pos + 4]) as usize;
    let tag = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
    if size32 < 8 || pos + size32 > data.len() {
        return Err(MediaError::InvalidBox("tamanho de subcaixa inválido".to_string()));
    }
    Ok((tag, &data[pos + 8..pos + size32], pos + size32))
}

fn compute_media_boxes_digest(
    moof_bytes: &[u8],
    mdat_bytes: &[u8],
    canonical_header: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(moof_bytes);
    hasher.update(mdat_bytes);
    hasher.update(canonical_header);
    hasher.finalize().into()
}

fn break_reason_to_u8(reason: BreakReason) -> u8 {
    match reason {
        BreakReason::Initial => 0,
        BreakReason::Focus => 1,
        BreakReason::Loss => 2,
        BreakReason::Device => 3,
    }
}

fn u8_to_break_reason(val: u8) -> Result<BreakReason, MediaError> {
    match val {
        0 => Ok(BreakReason::Initial),
        1 => Ok(BreakReason::Focus),
        2 => Ok(BreakReason::Loss),
        3 => Ok(BreakReason::Device),
        other => Err(MediaError::InvalidMetadata(format!(
            "break_reason inválido na caixa uuid: {other}"
        ))),
    }
}

fn read_u32_be(s: &[u8]) -> u32 {
    u32::from_be_bytes([s[0], s[1], s[2], s[3]])
}

fn read_u64_be(s: &[u8]) -> u64 {
    u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
}

fn read_i64_be(s: &[u8]) -> i64 {
    i64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
}
