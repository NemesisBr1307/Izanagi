use crate::engine::clock::{AUDIO_TIMESCALE_HZ, VIDEO_TIMESCALE_HZ};
use crate::media::{
    bytes_to_hex, wrap_box_32, MediaError, TRACK_ID_DISCORD_AUDIO, TRACK_ID_GAME_AUDIO,
    TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use mp4_atom::{Any, Avcc, Decode, Encode, Esds, FourCC, Header, ReadFrom};
use sha2::{Digest, Sha256};
use std::io::Cursor;

/// SPS e PPS mínimos válidos (Main Profile, sem start codes Annex B) para fixtures sintéticas.
pub fn default_synthetic_h264_sps_pps() -> (Vec<u8>, Vec<u8>) {
    let sps = vec![
        0x67, 0x4D, 0x40, 0x28, 0x9A, 0x64, 0x03, 0xC0, 0x11, 0x3F, 0x2E, 0x02, 0x20, 0x00, 0x00,
        0x03, 0x00, 0x20, 0x00, 0x00, 0x07, 0x81, 0xE3, 0x06, 0x32, 0xC0,
    ];
    let pps = vec![0x68, 0xEE, 0x3C, 0x80];
    (sps, pps)
}

/// AudioSpecificConfig padrão para AAC-LC 48 kHz estéreo (`[0x11, 0x90]`).
pub fn default_synthetic_aac_asc() -> Vec<u8> {
    vec![0x11, 0x90]
}

/// Configuração de mídia usada para gerar `init.mp4` de uma sessão (seções 7.1 e 8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitSegmentConfig {
    pub width: u32,
    pub height: u32,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub aac_audio_specific_config: Vec<u8>,
    pub aac_bitrate_bps: u32,
}

impl InitSegmentConfig {
    pub fn synthetic(width: u32, height: u32) -> Self {
        let (sps, pps) = default_synthetic_h264_sps_pps();
        Self {
            width,
            height,
            sps,
            pps,
            aac_audio_specific_config: default_synthetic_aac_asc(),
            aac_bitrate_bps: 128_000,
        }
    }

    pub fn validate(&self) -> Result<(), MediaError> {
        if self.width == 0
            || self.height == 0
            || self.width % 2 != 0
            || self.height % 2 != 0
            || self.width > u32::from(u16::MAX)
            || self.height > u32::from(u16::MAX)
        {
            return Err(MediaError::InvalidMetadata(format!(
                "dimensões de init inválidas (pares e <= 65535): {}x{}",
                self.width, self.height
            )));
        }
        if self.sps.len() < 4 || self.pps.is_empty() {
            return Err(MediaError::InvalidMetadata(
                "SPS/PPS ausentes ou curtos para avcC".to_string(),
            ));
        }
        if self.aac_audio_specific_config.len() < 2
            || self.aac_audio_specific_config.len() > 64
        {
            return Err(MediaError::InvalidMetadata(
                "AudioSpecificConfig AAC inválido".to_string(),
            ));
        }
        Ok(())
    }

    /// Calcula `config_hash` SHA-256 (64 hex chars) de codec, resolução, escalas e descritores.
    pub fn compute_config_hash_bytes(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(b"izanagi-init-v1");
        hasher.update(b"avc1");
        hasher.update(self.width.to_be_bytes());
        hasher.update(self.height.to_be_bytes());
        hasher.update((VIDEO_TIMESCALE_HZ as u32).to_be_bytes());
        hasher.update((AUDIO_TIMESCALE_HZ as u32).to_be_bytes());
        hasher.update((self.sps.len() as u32).to_be_bytes());
        hasher.update(&self.sps);
        hasher.update((self.pps.len() as u32).to_be_bytes());
        hasher.update(&self.pps);
        hasher.update((self.aac_audio_specific_config.len() as u32).to_be_bytes());
        hasher.update(&self.aac_audio_specific_config);
        hasher.update(self.aac_bitrate_bps.to_be_bytes());
        hasher.finalize().into()
    }

    pub fn compute_config_hash_hex(&self) -> String {
        bytes_to_hex(&self.compute_config_hash_bytes())
    }
}

/// Resumo validado de um `init.mp4` lido do disco.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedInitInfo {
    pub size_bytes: usize,
    pub track_ids: Vec<u32>,
    pub mvex_track_ids: Vec<u32>,
    pub has_avcc: bool,
    pub esds_count: usize,
}

/// Constrói um `init.mp4` fMP4 válido com `ftyp`, `moov`, 5 trilhas (1=vídeo, 2..5=AAC) e `mvex/trex`.
pub fn build_init_segment(cfg: &InitSegmentConfig) -> Result<Vec<u8>, MediaError> {
    cfg.validate()?;

    let ftyp = build_ftyp()?;
    let mvhd = build_mvhd(6)?;

    let video_trak = build_video_trak(cfg)?;
    let audio_tracks = [
        (TRACK_ID_GAME_AUDIO, "Jogo"),
        (TRACK_ID_DISCORD_AUDIO, "Discord"),
        (TRACK_ID_MIC_AUDIO, "Microfone"),
        (TRACK_ID_MIX_AUDIO, "Mix"),
    ];

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    moov_body.extend_from_slice(&video_trak);
    for (track_id, name) in audio_tracks {
        let trak = build_audio_trak(track_id, name, &cfg.aac_audio_specific_config, cfg.aac_bitrate_bps)?;
        moov_body.extend_from_slice(&trak);
    }

    let mvex = build_mvex(&[
        TRACK_ID_VIDEO,
        TRACK_ID_GAME_AUDIO,
        TRACK_ID_DISCORD_AUDIO,
        TRACK_ID_MIC_AUDIO,
        TRACK_ID_MIX_AUDIO,
    ])?;
    moov_body.extend_from_slice(&mvex);

    let moov = wrap_box_32(b"moov", &moov_body)?;
    let mut out = Vec::with_capacity(ftyp.len() + moov.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);

    // Autovalidação via mp4-atom na emissão para garantir conformidade BMFF.
    validate_init_segment(&out)?;
    Ok(out)
}

/// Valida um `init.mp4` verificando caixas `ftyp`/`moov` via `mp4-atom`, as 5 trilhas estáveis,
/// `avcC`, 4 `esds` e `mvex/trex`.
pub fn validate_init_segment(bytes: &[u8]) -> Result<ParsedInitInfo, MediaError> {
    let mut slice = bytes;
    let mut seen_ftyp = false;
    let mut moov_bytes: Option<&[u8]> = None;

    while !slice.is_empty() {
        let mut cursor = Cursor::new(slice);
        let header = Header::read_from(&mut cursor)
            .map_err(|e| MediaError::Mp4Atom(format!("Header em init.mp4: {e}")))?;
        let header_len = cursor.position() as usize;
        let body_len = header
            .size
            .ok_or_else(|| MediaError::InvalidBox("caixa sem tamanho em init.mp4".to_string()))?;
        let box_len = header_len
            .checked_add(body_len)
            .ok_or(MediaError::Overflow)?;
        if box_len > slice.len() {
            return Err(MediaError::InvalidBox(
                "caixa truncada em init.mp4".to_string(),
            ));
        }

        let box_slice = &slice[..box_len];
        let mut decode_slice = box_slice;
        let _atom = Any::decode(&mut decode_slice)
            .map_err(|e| MediaError::Mp4Atom(format!("Any::decode em init.mp4: {e}")))?;
        if !decode_slice.is_empty() {
            return Err(MediaError::InvalidBox(
                "bytes residuais ao decodar caixa em init.mp4".to_string(),
            ));
        }

        if header.kind == FourCC::new(b"ftyp") {
            seen_ftyp = true;
        } else if header.kind == FourCC::new(b"moov") {
            moov_bytes = Some(&box_slice[header_len..]);
        }

        slice = &slice[box_len..];
    }

    if !seen_ftyp {
        return Err(MediaError::InvalidBox("init.mp4 sem caixa ftyp".to_string()));
    }
    let moov_body =
        moov_bytes.ok_or_else(|| MediaError::InvalidBox("init.mp4 sem caixa moov".to_string()))?;

    let mut track_ids = Vec::new();
    let mut mvex_track_ids = Vec::new();
    let mut has_avcc = false;
    let mut esds_count = 0usize;

    for (tag, child_body) in iter_child_boxes(moov_body)? {
        if tag == *b"trak" {
            let (tid, trak_avcc, trak_esds) = inspect_trak(child_body)?;
            track_ids.push(tid);
            if trak_avcc {
                has_avcc = true;
            }
            esds_count += trak_esds;
        } else if tag == *b"mvex" {
            for (mv_tag, mv_body) in iter_child_boxes(child_body)? {
                if mv_tag == *b"trex" && mv_body.len() >= 8 {
                    let tid = u32::from_be_bytes([mv_body[4], mv_body[5], mv_body[6], mv_body[7]]);
                    mvex_track_ids.push(tid);
                }
            }
        }
    }

    let expected = vec![
        TRACK_ID_VIDEO,
        TRACK_ID_GAME_AUDIO,
        TRACK_ID_DISCORD_AUDIO,
        TRACK_ID_MIC_AUDIO,
        TRACK_ID_MIX_AUDIO,
    ];
    if track_ids != expected {
        return Err(MediaError::InvalidBox(format!(
            "IDs de trilha inesperados em init.mp4: {track_ids:?}"
        )));
    }
    if mvex_track_ids != expected {
        return Err(MediaError::InvalidBox(format!(
            "IDs de trex inesperados em init.mp4: {mvex_track_ids:?}"
        )));
    }
    if !has_avcc || esds_count != 4 {
        return Err(MediaError::InvalidBox(format!(
            "descritores incompletos em init.mp4 (has_avcc={has_avcc}, esds_count={esds_count})"
        )));
    }

    Ok(ParsedInitInfo {
        size_bytes: bytes.len(),
        track_ids,
        mvex_track_ids,
        has_avcc,
        esds_count,
    })
}

fn inspect_trak(trak_body: &[u8]) -> Result<(u32, bool, usize), MediaError> {
    let mut track_id = None;
    let mut has_avcc = false;
    let mut esds_count = 0usize;

    for (tag, body) in iter_child_boxes(trak_body)? {
        if tag == *b"tkhd" && body.len() >= 16 {
            let version = body[0];
            let tid_offset = if version == 1 { 20 } else { 12 };
            if body.len() >= tid_offset + 4 {
                track_id = Some(u32::from_be_bytes([
                    body[tid_offset],
                    body[tid_offset + 1],
                    body[tid_offset + 2],
                    body[tid_offset + 3],
                ]));
            }
        } else if tag == *b"mdia" {
            for (m_tag, m_body) in iter_child_boxes(body)? {
                if m_tag == *b"minf" {
                    for (minf_tag, minf_body) in iter_child_boxes(m_body)? {
                        if minf_tag == *b"stbl" {
                            for (stbl_tag, stbl_body) in iter_child_boxes(minf_body)? {
                                if stbl_tag == *b"stsd" && stbl_body.len() > 8 {
                                    for (entry_tag, entry_body) in
                                        iter_child_boxes(&stbl_body[8..])?
                                    {
                                        if entry_tag == *b"avc1" && entry_body.len() > 78 {
                                            for (sub_tag, sub_raw) in
                                                iter_child_boxes_with_raw(&entry_body[78..])?
                                            {
                                                if sub_tag == *b"avcC" {
                                                    let mut s = sub_raw;
                                                    Avcc::decode(&mut s).map_err(|e| {
                                                        MediaError::Mp4Atom(format!(
                                                            "Avcc::decode: {e}"
                                                        ))
                                                    })?;
                                                    has_avcc = true;
                                                }
                                            }
                                        } else if entry_tag == *b"mp4a" && entry_body.len() > 28 {
                                            for (sub_tag, sub_raw) in
                                                iter_child_boxes_with_raw(&entry_body[28..])?
                                            {
                                                if sub_tag == *b"esds" {
                                                    let mut s = sub_raw;
                                                    Esds::decode(&mut s).map_err(|e| {
                                                        MediaError::Mp4Atom(format!(
                                                            "Esds::decode: {e}"
                                                        ))
                                                    })?;
                                                    esds_count += 1;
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

    let tid = track_id
        .ok_or_else(|| MediaError::InvalidBox("trak sem tkhd válido em init.mp4".to_string()))?;
    Ok((tid, has_avcc, esds_count))
}

fn iter_child_boxes(data: &[u8]) -> Result<Vec<([u8; 4], &[u8])>, MediaError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + 8 > data.len() {
            return Err(MediaError::InvalidBox("cabeçalho BMFF truncado".to_string()));
        }
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let tag = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let (header_len, total_len) = if size32 == 1 {
            if pos + 16 > data.len() {
                return Err(MediaError::InvalidBox("largesize BMFF truncado".to_string()));
            }
            let size64 = u64::from_be_bytes([
                data[pos + 8],
                data[pos + 9],
                data[pos + 10],
                data[pos + 11],
                data[pos + 12],
                data[pos + 13],
                data[pos + 14],
                data[pos + 15],
            ]);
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
        out.push((tag, &data[pos + header_len..pos + total_len]));
        pos += total_len;
    }
    Ok(out)
}

fn iter_child_boxes_with_raw(data: &[u8]) -> Result<Vec<([u8; 4], &[u8])>, MediaError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + 8 > data.len() {
            return Err(MediaError::InvalidBox("cabeçalho BMFF truncado".to_string()));
        }
        let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let tag = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let total_len = size32 as usize;
        if total_len < 8 || pos + total_len > data.len() {
            return Err(MediaError::InvalidBox(
                "tamanho de subcaixa inválido".to_string(),
            ));
        }
        out.push((tag, &data[pos..pos + total_len]));
        pos += total_len;
    }
    Ok(out)
}

fn build_ftyp() -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(24);
    body.extend_from_slice(b"isom");
    body.extend_from_slice(&512u32.to_be_bytes());
    body.extend_from_slice(b"isom");
    body.extend_from_slice(b"iso6");
    body.extend_from_slice(b"mp41");
    body.extend_from_slice(b"avc1");
    wrap_box_32(b"ftyp", &body)
}

fn build_mvhd(next_track_id: u32) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(100);
    body.extend_from_slice(&[0u8; 4]); // FullBox v0, flags=0
    body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    body.extend_from_slice(&1000u32.to_be_bytes()); // timescale = 1000
    body.extend_from_slice(&0u32.to_be_bytes()); // duration = 0 (fragmentado)
    body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate = 1.0
    body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0
    body.extend_from_slice(&[0u8; 10]); // reserved
    write_unity_matrix(&mut body);
    body.extend_from_slice(&[0u8; 24]); // pre_defined
    body.extend_from_slice(&next_track_id.to_be_bytes());
    wrap_box_32(b"mvhd", &body)
}

fn build_tkhd(track_id: u32, is_video: bool, width: u32, height: u32) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(84);
    // flags = 0x000003 (enabled + in_movie), alternate_group = 0 (seção 8.1)
    body.extend_from_slice(&[0x00, 0x00, 0x00, 0x03]);
    body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    body.extend_from_slice(&track_id.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    body.extend_from_slice(&0u32.to_be_bytes()); // duration = 0
    body.extend_from_slice(&[0u8; 8]); // reserved
    body.extend_from_slice(&0i16.to_be_bytes()); // layer
    body.extend_from_slice(&0i16.to_be_bytes()); // alternate_group = 0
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

fn build_mdhd(timescale: u32) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(24);
    body.extend_from_slice(&[0u8; 4]); // FullBox v0
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&timescale.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&0x55C4u16.to_be_bytes()); // idioma "und"
    body.extend_from_slice(&0u16.to_be_bytes());
    wrap_box_32(b"mdhd", &body)
}

fn build_hdlr(handler_type: &[u8; 4], name: &str) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::with_capacity(24 + name.len() + 1);
    body.extend_from_slice(&[0u8; 4]); // FullBox v0
    body.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    body.extend_from_slice(handler_type);
    body.extend_from_slice(&[0u8; 12]); // reserved
    body.extend_from_slice(name.as_bytes());
    body.push(0); // null-terminated
    wrap_box_32(b"hdlr", &body)
}

fn build_dinf() -> Result<Vec<u8>, MediaError> {
    let url_box = wrap_box_32(b"url ", &[0x00, 0x00, 0x00, 0x01])?; // self-contained
    let mut dref_body = Vec::with_capacity(8 + url_box.len());
    dref_body.extend_from_slice(&[0u8; 4]);
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let dref = wrap_box_32(b"dref", &dref_body)?;
    wrap_box_32(b"dinf", &dref)
}

fn build_empty_sample_tables(stsd: &[u8]) -> Result<Vec<u8>, MediaError> {
    let stts = wrap_box_32(b"stts", &[0u8; 8])?;
    let stsc = wrap_box_32(b"stsc", &[0u8; 8])?;
    let stsz = wrap_box_32(b"stsz", &[0u8; 12])?;
    let stco = wrap_box_32(b"stco", &[0u8; 8])?;

    let mut body = Vec::with_capacity(stsd.len() + stts.len() + stsc.len() + stsz.len() + stco.len());
    body.extend_from_slice(stsd);
    body.extend_from_slice(&stts);
    body.extend_from_slice(&stsc);
    body.extend_from_slice(&stsz);
    body.extend_from_slice(&stco);
    wrap_box_32(b"stbl", &body)
}

fn build_video_trak(cfg: &InitSegmentConfig) -> Result<Vec<u8>, MediaError> {
    let tkhd = build_tkhd(TRACK_ID_VIDEO, true, cfg.width, cfg.height)?;
    let mdhd = build_mdhd(VIDEO_TIMESCALE_HZ as u32)?;
    let hdlr = build_hdlr(b"vide", "Video")?;
    let vmhd = wrap_box_32(b"vmhd", &[0x00, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0, 0])?;
    let dinf = build_dinf()?;

    let avcc = Avcc::new(&cfg.sps, &cfg.pps)
        .map_err(|e| MediaError::Mp4Atom(format!("Avcc::new: {e}")))?;
    let mut avcc_bytes = Vec::new();
    avcc.encode(&mut avcc_bytes)
        .map_err(|e| MediaError::Mp4Atom(format!("Avcc::encode: {e}")))?;

    let mut avc1_body = Vec::with_capacity(78 + avcc_bytes.len());
    avc1_body.extend_from_slice(&[0u8; 6]); // reserved
    avc1_body.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1_body.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    avc1_body.extend_from_slice(&(cfg.width as u16).to_be_bytes());
    avc1_body.extend_from_slice(&(cfg.height as u16).to_be_bytes());
    avc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
    avc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1_body.extend_from_slice(&0u32.to_be_bytes());
    avc1_body.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1_body.extend_from_slice(&[0u8; 32]); // compressorname
    avc1_body.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    avc1_body.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined
    avc1_body.extend_from_slice(&avcc_bytes);
    let avc1 = wrap_box_32(b"avc1", &avc1_body)?;

    let mut stsd_body = Vec::with_capacity(8 + avc1.len());
    stsd_body.extend_from_slice(&[0u8; 4]);
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&avc1);
    let stsd = wrap_box_32(b"stsd", &stsd_body)?;

    let stbl = build_empty_sample_tables(&stsd)?;
    let mut minf_body = Vec::with_capacity(vmhd.len() + dinf.len() + stbl.len());
    minf_body.extend_from_slice(&vmhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = wrap_box_32(b"minf", &minf_body)?;

    let mut mdia_body = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = wrap_box_32(b"mdia", &mdia_body)?;

    let mut trak_body = Vec::with_capacity(tkhd.len() + mdia.len());
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    wrap_box_32(b"trak", &trak_body)
}

fn build_audio_trak(
    track_id: u32,
    name: &str,
    aac_asc: &[u8],
    bitrate_bps: u32,
) -> Result<Vec<u8>, MediaError> {
    let tkhd = build_tkhd(track_id, false, 0, 0)?;
    let mdhd = build_mdhd(AUDIO_TIMESCALE_HZ as u32)?;
    let hdlr = build_hdlr(b"soun", name)?;
    let smhd = wrap_box_32(b"smhd", &[0u8; 8])?;
    let dinf = build_dinf()?;
    let esds = build_esds_box(track_id as u16, aac_asc, bitrate_bps)?;

    let mut mp4a_body = Vec::with_capacity(28 + esds.len());
    mp4a_body.extend_from_slice(&[0u8; 6]); // reserved
    mp4a_body.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    mp4a_body.extend_from_slice(&[0u8; 8]); // reserved
    mp4a_body.extend_from_slice(&2u16.to_be_bytes()); // channel_count = 2 (estéreo)
    mp4a_body.extend_from_slice(&16u16.to_be_bytes()); // sample_size = 16
    mp4a_body.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    mp4a_body.extend_from_slice(&0u16.to_be_bytes()); // reserved
    mp4a_body.extend_from_slice(&((AUDIO_TIMESCALE_HZ as u32) << 16).to_be_bytes());
    mp4a_body.extend_from_slice(&esds);
    let mp4a = wrap_box_32(b"mp4a", &mp4a_body)?;

    let mut stsd_body = Vec::with_capacity(8 + mp4a.len());
    stsd_body.extend_from_slice(&[0u8; 4]);
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&mp4a);
    let stsd = wrap_box_32(b"stsd", &stsd_body)?;

    let stbl = build_empty_sample_tables(&stsd)?;
    let mut minf_body = Vec::with_capacity(smhd.len() + dinf.len() + stbl.len());
    minf_body.extend_from_slice(&smhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = wrap_box_32(b"minf", &minf_body)?;

    let mut mdia_body = Vec::with_capacity(mdhd.len() + hdlr.len() + minf.len());
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = wrap_box_32(b"mdia", &mdia_body)?;

    let mut trak_body = Vec::with_capacity(tkhd.len() + mdia.len());
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    wrap_box_32(b"trak", &trak_body)
}

fn build_esds_box(es_id: u16, asc: &[u8], bitrate_bps: u32) -> Result<Vec<u8>, MediaError> {
    let mut dec_specific = Vec::with_capacity(2 + asc.len());
    dec_specific.push(0x05);
    dec_specific.push(asc.len() as u8);
    dec_specific.extend_from_slice(asc);

    let mut dec_config_body = Vec::with_capacity(13 + dec_specific.len());
    dec_config_body.push(0x40); // MPEG-4 Audio
    dec_config_body.push(0x15); // Audio stream
    dec_config_body.extend_from_slice(&[0x00, 0x06, 0x00]); // bufferSizeDB
    dec_config_body.extend_from_slice(&bitrate_bps.to_be_bytes());
    dec_config_body.extend_from_slice(&bitrate_bps.to_be_bytes());
    dec_config_body.extend_from_slice(&dec_specific);

    let mut dec_config = Vec::with_capacity(2 + dec_config_body.len());
    dec_config.push(0x04);
    dec_config.push(dec_config_body.len() as u8);
    dec_config.extend_from_slice(&dec_config_body);

    let sl_config = [0x06u8, 0x01, 0x02];

    let mut es_desc_body = Vec::with_capacity(3 + dec_config.len() + sl_config.len());
    es_desc_body.extend_from_slice(&es_id.to_be_bytes());
    es_desc_body.push(0x00);
    es_desc_body.extend_from_slice(&dec_config);
    es_desc_body.extend_from_slice(&sl_config);

    let mut body = Vec::with_capacity(6 + es_desc_body.len());
    body.extend_from_slice(&[0u8; 4]); // FullBox v0
    body.push(0x03);
    body.push(es_desc_body.len() as u8);
    body.extend_from_slice(&es_desc_body);

    let raw = wrap_box_32(b"esds", &body)?;
    // Garante compatibilidade imediata com mp4-atom::Esds.
    let mut s = raw.as_slice();
    Esds::decode(&mut s).map_err(|e| MediaError::Mp4Atom(format!("Esds::decode: {e}")))?;
    Ok(raw)
}

fn build_mvex(track_ids: &[u32]) -> Result<Vec<u8>, MediaError> {
    let mut body = Vec::new();
    for &tid in track_ids {
        let mut trex_body = Vec::with_capacity(24);
        trex_body.extend_from_slice(&[0u8; 4]); // FullBox v0
        trex_body.extend_from_slice(&tid.to_be_bytes());
        trex_body.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
        trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_duration
        trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
        trex_body.extend_from_slice(&0u32.to_be_bytes()); // default_sample_flags
        let trex = wrap_box_32(b"trex", &trex_body)?;
        body.extend_from_slice(&trex);
    }
    wrap_box_32(b"mvex", &body)
}

fn write_unity_matrix(buf: &mut Vec<u8>) {
    for val in [
        0x0001_0000u32,
        0,
        0,
        0,
        0x0001_0000,
        0,
        0,
        0,
        0x4000_0000,
    ] {
        buf.extend_from_slice(&val.to_be_bytes());
    }
}
