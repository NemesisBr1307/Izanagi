use crate::audio::mixer::{f32_stereo_to_pcm16_interleaved, MixedAudioBlock};
use crate::audio::resample::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ};
use crate::audio::AudioError;
use crate::media::{
    TRACK_ID_DISCORD_AUDIO, TRACK_ID_GAME_AUDIO, TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO,
};
use serde::{Deserialize, Serialize};

/// Tamanho fixo de uma unidade de acesso AAC-LC em amostras a 48 kHz (seção 6.3).
pub const AAC_FRAME_SAMPLES: u32 = 1_024;
/// Bitrate padrão por trilha AAC-LC (128 kbit/s = 16.000 bytes/s).
pub const DEFAULT_AAC_BITRATE_BPS: u32 = 128_000;
/// Priming MDCT padrão para AAC-LC quando o MFT não declara valor específico (1.024 amostras).
pub const DEFAULT_AAC_PRIMING_SAMPLES: u32 = 1_024;
/// Profile/Level Indication AAC-LC L2 (`0x29`, padrão Microsoft AAC Audio Encoder MFT).
pub const AAC_LC_PROFILE_LEVEL_INDICATION: u32 = 0x29;
/// IDs estáveis das 4 trilhas de áudio no fMP4 (`2=Jogo`, `3=Discord`, `4=Microfone`, `5=Mix`).
pub const AUDIO_TRACK_IDS: [u32; 4] = [
    TRACK_ID_GAME_AUDIO,
    TRACK_ID_DISCORD_AUDIO,
    TRACK_ID_MIC_AUDIO,
    TRACK_ID_MIX_AUDIO,
];

/// Configuração compartilhada dos 4 encoders AAC-LC 48 kHz estéreo (seção 6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AacEncoderConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate_bps: u32,
    /// `0` = payload cru (raw AAC access units sem cabeçalho ADTS, exigido pelo fMP4 `mp4a`/`esds`).
    pub payload_type: u32,
    pub profile_level_indication: u32,
}

impl Default for AacEncoderConfig {
    fn default() -> Self {
        Self {
            sample_rate: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS as u16,
            bitrate_bps: DEFAULT_AAC_BITRATE_BPS,
            payload_type: 0,
            profile_level_indication: AAC_LC_PROFILE_LEVEL_INDICATION,
        }
    }
}

impl AacEncoderConfig {
    pub fn validate(&self) -> Result<(), AudioError> {
        if self.sample_rate != AUDIO_SAMPLE_RATE_HZ {
            return Err(AudioError::InvalidConfig(format!(
                "encoder AAC do MVP requer 48 kHz, recebeu {} Hz",
                self.sample_rate
            )));
        }
        if self.channels != 2 {
            return Err(AudioError::InvalidConfig(format!(
                "encoder AAC do MVP requer 2 canais (estéreo), recebeu {}",
                self.channels
            )));
        }
        if !(64_000..=320_000).contains(&self.bitrate_bps) {
            return Err(AudioError::InvalidConfig(format!(
                "bitrate AAC fora da faixa permitida (64..=320 kbps): {}",
                self.bitrate_bps
            )));
        }
        if self.payload_type != 0 {
            return Err(AudioError::InvalidConfig(format!(
                "payload_type AAC deve ser 0 (payload cru para fMP4), recebeu {}",
                self.payload_type
            )));
        }
        Ok(())
    }

    /// Taxa média em bytes/s para `MF_MT_AUDIO_AVG_BYTES_PER_SECOND` (`16_000` em 128 kbps).
    pub const fn avg_bytes_per_second(&self) -> u32 {
        self.bitrate_bps / 8
    }
}

/// Constrói o `AudioSpecificConfig` MPEG-4 (ISO/IEC 14496-3) para AAC-LC (AOT=2).
/// Para 48 kHz estéreo produz exatamente `[0x11, 0x90]`.
pub fn build_aac_lc_audio_specific_config(
    sample_rate: u32,
    channels: u16,
) -> Result<Vec<u8>, AudioError> {
    let freq_idx: u16 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        _ => {
            return Err(AudioError::InvalidConfig(format!(
                "taxa de amostragem não suportada para AudioSpecificConfig AAC-LC: {sample_rate}"
            )));
        }
    };
    if channels == 0 || channels > 7 {
        return Err(AudioError::InvalidConfig(format!(
            "contagem de canais inválida para AudioSpecificConfig AAC-LC: {channels}"
        )));
    }

    // 5 bits audioObjectType (2 = AAC-LC) | 4 bits samplingFrequencyIndex | 4 bits channelConfig | 3 bits zero
    let aot: u16 = 2;
    let word: u16 = (aot << 11) | (freq_idx << 7) | (channels << 3);
    Ok(word.to_be_bytes().to_vec())
}

/// Extrai o `AudioSpecificConfig` bruto de `MF_MT_USER_DATA` retornado pelo MFT AAC do Windows.
/// No Media Foundation, os primeiros 12 bytes correspondem ao cabeçalho `HEAACWAVEINFO`, seguidos
/// diretamente pelos bytes do `AudioSpecificConfig` (ex.: `[0x11, 0x90]`).
pub fn extract_aac_audio_specific_config(mf_user_data: &[u8]) -> Option<Vec<u8>> {
    const HEAACWAVEINFO_HEADER_LEN: usize = 12;
    if mf_user_data.len() >= HEAACWAVEINFO_HEADER_LEN + 2 {
        let asc = &mf_user_data[HEAACWAVEINFO_HEADER_LEN..];
        if (2..=64).contains(&asc.len()) {
            return Some(asc.to_vec());
        }
    }
    if (2..=8).contains(&mf_user_data.len()) {
        // Caso já seja o AudioSpecificConfig puro sem cabeçalho HEAACWAVEINFO.
        return Some(mf_user_data.to_vec());
    }
    None
}

/// Pacote AAC-LC cru normalizado em escala de 48 kHz alinhado ao relógio monotônico da sessão.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAacPacket {
    pub track_id: u32,
    pub run_no: u32,
    /// PTS inicial da unidade AAC na escala de 48 kHz (monotônico).
    pub pts_48k: u64,
    /// Duração fixa de 1.024 amostras a 48 kHz.
    pub duration_48k: u32,
    /// Amostras iniciais de priming MDCT a ocultar quando esta é a 1ª unidade de um `run_no`.
    pub priming_trim_samples: u32,
    /// Amostras finais de padding a ocultar quando esta é a última unidade drenada de um `run_no`.
    pub trailing_trim_samples: u32,
    /// Payload cru AAC-LC (sem cabeçalho ADTS).
    pub raw_aac: Vec<u8>,
}

/// Interface uniforme para cada uma das 4 instâncias independentes de encoder AAC-LC
/// (implementada pelo MFT real no Windows e por `SyntheticAacEncoder` nos testes determinísticos).
pub trait AacTrackEncoder {
    fn track_id(&self) -> u32;
    fn audio_specific_config(&self) -> &[u8];
    fn priming_samples(&self) -> u32;

    /// Alimenta quadros PCM16 estéreo intercalados (`L0, R0, L1, R1, ...`) com PTS inicial em 48 kHz
    /// e retorna todas as unidades AAC-LC cruas produzidas.
    fn encode_pcm16_interleaved(
        &mut self,
        pcm16: &[i16],
        pts_48k: u64,
        run_no: u32,
    ) -> Result<Vec<EncodedAacPacket>, AudioError>;

    /// Drena o pipeline do encoder ao entrar em pausa `Paused(A)` ou encerramento, emitindo
    /// qualquer quadro residual com `trailing_trim_samples` preenchido.
    fn drain(&mut self) -> Result<Vec<EncodedAacPacket>, AudioError>;

    /// Reseta o encoder para iniciar um novo `run_no` limpo após pausa (sem reutilizar restos da
    /// sequência anterior).
    fn reset_for_new_run(&mut self) -> Result<(), AudioError>;
}

/// Encoder AAC-LC determinístico em Rust puro para validação contínua no CI sem hardware Windows.
/// Reproduz exatamente o enquadramento de 1.024 amostras, compensação de priming MDCT no início de
/// cada `run_no`, continuidade sem priming repetido entre fragmentos de 5 s e padding no `drain()`.
#[derive(Debug, Clone)]
pub struct SyntheticAacEncoder {
    track_id: u32,
    asc: Vec<u8>,
    priming_samples: u32,
    pcm_pending: Vec<i16>,
    current_run_no: u32,
    next_packet_pts_48k: Option<u64>,
    emitted_in_run: u64,
}

impl SyntheticAacEncoder {
    pub fn new(track_id: u32, cfg: AacEncoderConfig, priming_samples: u32) -> Result<Self, AudioError> {
        cfg.validate()?;
        let asc = build_aac_lc_audio_specific_config(cfg.sample_rate, cfg.channels)?;
        Ok(Self {
            track_id,
            asc,
            priming_samples,
            pcm_pending: Vec::with_capacity((AAC_FRAME_SAMPLES as usize) * AUDIO_CHANNELS * 2),
            current_run_no: 1,
            next_packet_pts_48k: None,
            emitted_in_run: 0,
        })
    }

    fn build_synthetic_frame_payload(&self, frame_pcm: &[i16], pts_48k: u64) -> Vec<u8> {
        // Payload determinístico compacto (~32 bytes) carregando identidade de trilha, energia RMS
        // e assinatura espectral simples para permitir verificação ponta-a-ponta sem decodificador externo.
        let mut energy_acc = 0.0f64;
        let mut peak: i32 = 0;
        let mut zero_crossings: u32 = 0;
        let mut prev_l: i16 = 0;
        for chunk in frame_pcm.chunks_exact(2) {
            let l = chunk[0];
            let r = chunk[1];
            energy_acc += f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r);
            peak = peak.max(i32::from(l).abs()).max(i32::from(r).abs());
            if (prev_l <= 0 && l > 0) || (prev_l >= 0 && l < 0) {
                zero_crossings = zero_crossings.saturating_add(1);
            }
            prev_l = l;
        }
        let rms = (energy_acc / (frame_pcm.len().max(1) as f64)).sqrt() as u16;

        let mut payload = Vec::with_capacity(32);
        payload.extend_from_slice(b"IAAC"); // 4 bytes marcador de teste sintético
        payload.extend_from_slice(&self.track_id.to_be_bytes()); // 4
        payload.extend_from_slice(&self.current_run_no.to_be_bytes()); // 4
        payload.extend_from_slice(&pts_48k.to_be_bytes()); // 8
        payload.extend_from_slice(&rms.to_be_bytes()); // 2
        payload.extend_from_slice(&(peak as u16).to_be_bytes()); // 2
        payload.extend_from_slice(&zero_crossings.to_be_bytes()); // 4
        payload.extend_from_slice(&self.priming_samples.to_be_bytes()); // 4 -> total 32
        payload
    }
}

impl AacTrackEncoder for SyntheticAacEncoder {
    fn track_id(&self) -> u32 {
        self.track_id
    }

    fn audio_specific_config(&self) -> &[u8] {
        &self.asc
    }

    fn priming_samples(&self) -> u32 {
        self.priming_samples
    }

    fn encode_pcm16_interleaved(
        &mut self,
        pcm16: &[i16],
        pts_48k: u64,
        run_no: u32,
    ) -> Result<Vec<EncodedAacPacket>, AudioError> {
        if pcm16.is_empty() {
            return Ok(Vec::new());
        }
        if pcm16.len() % AUDIO_CHANNELS != 0 {
            return Err(AudioError::InvalidConfig(
                "buffer PCM16 estéreo deve ter contagem par de amostras".to_string(),
            ));
        }

        if self.next_packet_pts_48k.is_none() {
            self.current_run_no = run_no;
            self.next_packet_pts_48k = Some(pts_48k);
        } else if run_no != self.current_run_no {
            self.reset_for_new_run()?;
            self.current_run_no = run_no;
            self.next_packet_pts_48k = Some(pts_48k);
        }

        self.pcm_pending.extend_from_slice(pcm16);

        let frame_i16_len = (AAC_FRAME_SAMPLES as usize) * AUDIO_CHANNELS;
        let mut out = Vec::new();
        while self.pcm_pending.len() >= frame_i16_len {
            let frame_slice: Vec<i16> = self.pcm_pending.drain(..frame_i16_len).collect();
            let pkt_pts = self.next_packet_pts_48k.unwrap_or(pts_48k);
            let priming = if self.emitted_in_run == 0 {
                self.priming_samples
            } else {
                0
            };
            let raw_aac = self.build_synthetic_frame_payload(&frame_slice, pkt_pts);
            out.push(EncodedAacPacket {
                track_id: self.track_id,
                run_no: self.current_run_no,
                pts_48k: pkt_pts,
                duration_48k: AAC_FRAME_SAMPLES,
                priming_trim_samples: priming,
                trailing_trim_samples: 0,
                raw_aac,
            });
            self.next_packet_pts_48k = Some(pkt_pts.saturating_add(u64::from(AAC_FRAME_SAMPLES)));
            self.emitted_in_run = self.emitted_in_run.saturating_add(1);
        }

        Ok(out)
    }

    fn drain(&mut self) -> Result<Vec<EncodedAacPacket>, AudioError> {
        let mut out = Vec::new();
        let frame_i16_len = (AAC_FRAME_SAMPLES as usize) * AUDIO_CHANNELS;

        if !self.pcm_pending.is_empty() {
            let valid_frames = (self.pcm_pending.len() / AUDIO_CHANNELS) as u32;
            let trailing_pad = AAC_FRAME_SAMPLES.saturating_sub(valid_frames);
            let mut padded = std::mem::take(&mut self.pcm_pending);
            padded.resize(frame_i16_len, 0);

            let pkt_pts = self.next_packet_pts_48k.unwrap_or(0);
            let priming = if self.emitted_in_run == 0 {
                self.priming_samples
            } else {
                0
            };
            let raw_aac = self.build_synthetic_frame_payload(&padded, pkt_pts);
            out.push(EncodedAacPacket {
                track_id: self.track_id,
                run_no: self.current_run_no,
                pts_48k: pkt_pts,
                duration_48k: AAC_FRAME_SAMPLES,
                priming_trim_samples: priming,
                trailing_trim_samples: trailing_pad,
                raw_aac,
            });
            self.next_packet_pts_48k = Some(pkt_pts.saturating_add(u64::from(AAC_FRAME_SAMPLES)));
            self.emitted_in_run = self.emitted_in_run.saturating_add(1);
        }

        Ok(out)
    }

    fn reset_for_new_run(&mut self) -> Result<(), AudioError> {
        self.pcm_pending.clear();
        self.next_packet_pts_48k = None;
        self.emitted_in_run = 0;
        Ok(())
    }
}

/// Conjunto de 4 encoders AAC-LC simultâneos e independentes (`Jogo`, `Discord`, `Microfone`, `Mix`),
/// convertendo blocos fixos de 480 quadros do `AudioMixer48k` em pacotes AAC-LC de 1.024 amostras
/// contínuos entre fragmentos de ~5 s.
pub struct FourTrackAacEncoderSet<E: AacTrackEncoder> {
    encoders: [E; 4],
    pcm_scratch: Vec<i16>,
}

impl<E: AacTrackEncoder> FourTrackAacEncoderSet<E> {
    pub fn from_instances(encoders: [E; 4]) -> Self {
        Self {
            encoders,
            pcm_scratch: Vec::with_capacity(480 * AUDIO_CHANNELS),
        }
    }

    pub fn audio_specific_config(&self) -> &[u8] {
        self.encoders[0].audio_specific_config()
    }

    pub fn priming_samples_per_track(&self) -> [u32; 4] {
        [
            self.encoders[0].priming_samples(),
            self.encoders[1].priming_samples(),
            self.encoders[2].priming_samples(),
            self.encoders[3].priming_samples(),
        ]
    }

    /// Codifica um bloco de 480 amostras (10 ms a 48 kHz) vindo do `AudioMixer48k` nas 4 trilhas
    /// simultaneamente, retornando `[Jogo, Discord, Microfone, Mix]`.
    pub fn encode_mixed_block(
        &mut self,
        block: &MixedAudioBlock,
    ) -> Result<[Vec<EncodedAacPacket>; 4], AudioError> {
        let mut results: [Vec<EncodedAacPacket>; 4] = Default::default();
        for (idx, enc) in self.encoders.iter_mut().enumerate() {
            f32_stereo_to_pcm16_interleaved(block.track_f32(idx), &mut self.pcm_scratch);
            results[idx] =
                enc.encode_pcm16_interleaved(&self.pcm_scratch, block.pts_48k, block.run_no)?;
        }
        Ok(results)
    }

    /// Drena todos os 4 encoders AAC no fechamento de um trecho (pausa `Paused(A)` ou parada).
    pub fn drain_all(&mut self) -> Result<[Vec<EncodedAacPacket>; 4], AudioError> {
        let mut results: [Vec<EncodedAacPacket>; 4] = Default::default();
        for (idx, enc) in self.encoders.iter_mut().enumerate() {
            results[idx] = enc.drain()?;
        }
        Ok(results)
    }

    /// Reseta os 4 encoders para iniciar uma nova sequência (`run_no + 1`) após pausa.
    pub fn reset_all_for_new_run(&mut self) -> Result<(), AudioError> {
        for enc in self.encoders.iter_mut() {
            enc.reset_for_new_run()?;
        }
        Ok(())
    }
}

impl FourTrackAacEncoderSet<SyntheticAacEncoder> {
    pub fn new_synthetic(
        cfg: AacEncoderConfig,
        priming_samples: u32,
    ) -> Result<Self, AudioError> {
        let e0 = SyntheticAacEncoder::new(AUDIO_TRACK_IDS[0], cfg, priming_samples)?;
        let e1 = SyntheticAacEncoder::new(AUDIO_TRACK_IDS[1], cfg, priming_samples)?;
        let e2 = SyntheticAacEncoder::new(AUDIO_TRACK_IDS[2], cfg, priming_samples)?;
        let e3 = SyntheticAacEncoder::new(AUDIO_TRACK_IDS[3], cfg, priming_samples)?;
        Ok(Self::from_instances([e0, e1, e2, e3]))
    }
}

#[cfg(windows)]
pub use win_aac::MfAacEncoder;

#[cfg(windows)]
impl FourTrackAacEncoderSet<MfAacEncoder> {
    /// Ativa 4 instâncias independentes de `IMFTransform` AAC-LC via Media Foundation.
    /// Se qualquer uma das 4 ativações falhar, retorna `AudioError::AacQuadEncoderUnavailable`
    /// antes de armar a sessão (seção 6.3).
    pub fn new_windows(cfg: AacEncoderConfig) -> Result<Self, AudioError> {
        cfg.validate()?;
        let mut instances = Vec::with_capacity(4);
        for &track_id in &AUDIO_TRACK_IDS {
            match MfAacEncoder::new(track_id, cfg) {
                Ok(enc) => instances.push(enc),
                Err(err) => {
                    return Err(AudioError::AacQuadEncoderUnavailable(format!(
                        "falha ao ativar 4 instâncias AAC-LC simultâneas (falhou na trilha {track_id}): {err}. Perfil de exportação dupla indisponível."
                    )));
                }
            }
        }
        let arr: [MfAacEncoder; 4] = instances.try_into().map_err(|_| {
            AudioError::AacQuadEncoderUnavailable(
                "menos de 4 instâncias AAC-LC ativadas".to_string(),
            )
        })?;
        Ok(Self::from_instances(arr))
    }
}

#[cfg(not(windows))]
#[derive(Debug)]
pub struct MfAacEncoder {
    track_id: u32,
    asc: Vec<u8>,
}

#[cfg(not(windows))]
impl MfAacEncoder {
    pub fn new(_track_id: u32, _cfg: AacEncoderConfig) -> Result<Self, AudioError> {
        Err(AudioError::UnsupportedPlatform)
    }

    pub fn track_id(&self) -> u32 {
        self.track_id
    }

    pub fn audio_specific_config(&self) -> &[u8] {
        &self.asc
    }
}

#[cfg(windows)]
mod win_aac {
    use super::{
        build_aac_lc_audio_specific_config, extract_aac_audio_specific_config, AacEncoderConfig,
        AacTrackEncoder, EncodedAacPacket, AAC_FRAME_SAMPLES, DEFAULT_AAC_PRIMING_SAMPLES,
    };
    use crate::audio::resample::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE_HZ};
    use crate::audio::AudioError;
    use crate::daemon::clock::HNS_PER_SECOND;
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::ptr::null_mut;
    use windows::core::{HRESULT, PWSTR};
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFShutdown, IMFTransform,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFShutdown, MFStartup, MFTEnumEx,
        MFAudioFormat_AAC, MFAudioFormat_PCM, MFMediaType_Audio, MFSTARTUP_NOSOCKET,
        MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
        MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
        MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_COMMAND_FLUSH,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
        MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO,
        MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
        MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
        MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
        MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA, MF_VERSION,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
    };

    const HR_MF_E_TRANSFORM_NEED_MORE_INPUT: HRESULT = HRESULT(0xC00D_6D72_u32 as i32);
    const HR_MF_E_TRANSFORM_STREAM_CHANGE: HRESULT = HRESULT(0xC00D_6D61_u32 as i32);
    const HR_MF_E_NOTACCEPTING: HRESULT = HRESULT(0xC00D_36B5_u32 as i32);
    const MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG: u32 = 0x0000_0100;
    const MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG: u32 = 0x0000_0200;

    struct ComScope {
        should_uninit: bool,
    }

    impl ComScope {
        fn enter_mta() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let should_uninit = hr.is_ok() && hr != RPC_E_CHANGED_MODE;
            Self { should_uninit }
        }
    }

    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct MfScope;

    impl MfScope {
        fn startup() -> Result<Self, AudioError> {
            unsafe {
                MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                    .map_err(|e| AudioError::AacEncoderError(format!("MFStartup falhou: {e}")))?;
            }
            Ok(Self)
        }
    }

    impl Drop for MfScope {
        fn drop(&mut self) {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }

    /// Instância independente do encoder AAC-LC via Windows Media Foundation (`IMFTransform`).
    /// Cada uma das 4 trilhas (`Jogo`, `Discord`, `Microfone`, `Mix`) possui sua própria instância
    /// contínua entre fragmentos de ~5 s, sem reiniciar priming MDCT a cada segmento.
    pub struct MfAacEncoder {
        track_id: u32,
        friendly_name: String,
        config: AacEncoderConfig,
        mft: IMFTransform,
        audio_specific_config: Vec<u8>,
        priming_samples: u32,
        mft_provides_output_samples: bool,
        output_buffer_size: u32,
        current_run_no: u32,
        next_output_pts_48k: Option<u64>,
        total_input_frames_in_run: u64,
        emitted_packets_in_run: u64,
        streaming_started: bool,
        // Drop order seguro: MFT é liberado antes de MFShutdown e CoUninitialize.
        _mf_scope: MfScope,
        _com_scope: ComScope,
    }

    impl MfAacEncoder {
        pub fn new(track_id: u32, config: AacEncoderConfig) -> Result<Self, AudioError> {
            config.validate()?;
            let com_scope = ComScope::enter_mta();
            let mf_scope = MfScope::startup()?;

            let output_type_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_AAC,
            };
            let flags = MFT_ENUM_FLAG(
                MFT_ENUM_FLAG_SYNCMFT.0
                    | MFT_ENUM_FLAG_ASYNCMFT.0
                    | MFT_ENUM_FLAG_SORTANDFILTER.0,
            );
            let activates = enumerate_aac_mfts(flags, &output_type_info);
            if activates.is_empty() {
                return Err(AudioError::AacQuadEncoderUnavailable(
                    "nenhum MFT encoder AAC encontrado via MFTEnumEx".to_string(),
                ));
            }

            let mut last_err = String::new();
            for activate in activates {
                let name = read_friendly_name(&activate)
                    .unwrap_or_else(|| "Microsoft AAC Audio Encoder MFT".to_string());
                match Self::try_init_activate(track_id, &activate, name, config) {
                    Ok((
                        mft,
                        friendly_name,
                        asc,
                        mft_provides_output_samples,
                        output_buffer_size,
                    )) => {
                        return Ok(Self {
                            track_id,
                            friendly_name,
                            config,
                            mft,
                            audio_specific_config: asc,
                            priming_samples: DEFAULT_AAC_PRIMING_SAMPLES,
                            mft_provides_output_samples,
                            output_buffer_size,
                            current_run_no: 1,
                            next_output_pts_48k: None,
                            total_input_frames_in_run: 0,
                            emitted_packets_in_run: 0,
                            streaming_started: true,
                            _mf_scope: mf_scope,
                            _com_scope: com_scope,
                        });
                    }
                    Err(e) => {
                        last_err = e.to_string();
                    }
                }
            }

            Err(AudioError::AacEncoderError(format!(
                "nenhum MFT AAC pôde ser configurado para trilha {track_id}: {last_err}"
            )))
        }

        pub fn friendly_name(&self) -> &str {
            &self.friendly_name
        }

        pub fn config(&self) -> AacEncoderConfig {
            self.config
        }

        /// Mede empiricamente o atraso inicial de priming MDCT enviando um impulso sintético em
        /// uma sonda isolada e resetando o encoder em seguida (seção 6.3).
        pub fn measure_priming_samples(&mut self) -> Result<u32, AudioError> {
            // Alimenta 4 blocos de 1.024 amostras com impulso no quadro 0 para verificar quantos
            // quadros de aquecimento/atraso o MFT produz antes de drenar.
            let mut impulse = vec![0i16; (AAC_FRAME_SAMPLES as usize) * AUDIO_CHANNELS];
            impulse[0] = 28_000;
            impulse[1] = 28_000;
            let silence = vec![0i16; (AAC_FRAME_SAMPLES as usize) * AUDIO_CHANNELS];

            let mut packets = self.encode_pcm16_interleaved(&impulse, 0, 1)?;
            for i in 1..4u64 {
                packets.extend(self.encode_pcm16_interleaved(
                    &silence,
                    i * u64::from(AAC_FRAME_SAMPLES),
                    1,
                )?);
            }
            packets.extend(self.drain()?);
            let input_frames = 4 * u64::from(AAC_FRAME_SAMPLES);
            let output_frames = (packets.len() as u64) * u64::from(AAC_FRAME_SAMPLES);
            // O excesso de quadros produzidos no drain reflete o priming MDCT + flush do MFT.
            let measured = if output_frames > input_frames {
                ((output_frames - input_frames) as u32).min(4_096)
            } else {
                DEFAULT_AAC_PRIMING_SAMPLES
            };
            self.priming_samples = measured.max(DEFAULT_AAC_PRIMING_SAMPLES);
            self.reset_for_new_run()?;
            Ok(self.priming_samples)
        }

        fn try_init_activate(
            track_id: u32,
            activate: &IMFActivate,
            friendly_name: String,
            config: AacEncoderConfig,
        ) -> Result<(IMFTransform, String, Vec<u8>, bool, u32), AudioError> {
            let mft: IMFTransform = unsafe {
                activate.ActivateObject::<IMFTransform>().map_err(|e| {
                    AudioError::AacEncoderError(format!(
                        "ActivateObject AAC (trilha {track_id}) falhou: {e}"
                    ))
                })?
            };

            let in_type = build_pcm16_input_type(config)?;
            unsafe {
                mft.SetInputType(0, &in_type, 0).map_err(|e| {
                    AudioError::AacEncoderError(format!(
                        "SetInputType PCM16 (trilha {track_id}) falhou: {e}"
                    ))
                })?;
            }

            let out_type = build_aac_output_type(config)?;
            unsafe {
                mft.SetOutputType(0, &out_type, 0).map_err(|e| {
                    AudioError::AacEncoderError(format!(
                        "SetOutputType AAC-LC (trilha {track_id}) falhou: {e}"
                    ))
                })?;
            }

            let asc = read_audio_specific_config(&mft, config)?;

            let out_info = unsafe {
                mft.GetOutputStreamInfo(0).map_err(|e| {
                    AudioError::AacEncoderError(format!("GetOutputStreamInfo AAC falhou: {e}"))
                })?
            };
            let provides = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG))
                != 0;
            let buf_size = out_info.cbSize.max(4_096);

            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            Ok((mft, friendly_name, asc, provides, buf_size))
        }

        fn drain_available_outputs(
            &mut self,
            outputs: &mut Vec<EncodedAacPacket>,
        ) -> Result<(), AudioError> {
            loop {
                match self.pull_one_output(outputs)? {
                    PullOutcome::GotPacket => {}
                    PullOutcome::NeedMoreInput => break,
                    PullOutcome::StreamChange => {
                        if let Ok(new_type) = unsafe { self.mft.GetOutputAvailableType(0, 0) } {
                            let _ = unsafe { self.mft.SetOutputType(0, &new_type, 0) };
                        }
                        if let Ok(info) = unsafe { self.mft.GetOutputStreamInfo(0) } {
                            self.mft_provides_output_samples = (info.dwFlags
                                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG
                                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG))
                                != 0;
                            self.output_buffer_size = info.cbSize.max(4_096);
                        }
                        if let Ok(asc) = read_audio_specific_config(&self.mft, self.config) {
                            self.audio_specific_config = asc;
                        }
                    }
                }
            }
            Ok(())
        }

        fn pull_one_output(
            &mut self,
            outputs: &mut Vec<EncodedAacPacket>,
        ) -> Result<PullOutcome, AudioError> {
            let provided_sample: Option<IMFSample> = if self.mft_provides_output_samples {
                None
            } else {
                let sample = unsafe {
                    MFCreateSample().map_err(|e| {
                        AudioError::AacEncoderError(format!("MFCreateSample (AAC out) falhou: {e}"))
                    })?
                };
                let buf = unsafe {
                    MFCreateMemoryBuffer(self.output_buffer_size.max(8_192)).map_err(|e| {
                        AudioError::AacEncoderError(format!(
                            "MFCreateMemoryBuffer (AAC out) falhou: {e}"
                        ))
                    })?
                };
                unsafe {
                    sample.AddBuffer(&buf).map_err(|e| {
                        AudioError::AacEncoderError(format!("AddBuffer (AAC out) falhou: {e}"))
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
                    if let Some(sample) = sample_out {
                        let raw_aac = extract_sample_bytes(&sample)?;
                        if !raw_aac.is_empty() {
                            let pts_48k = self.next_output_pts_48k.unwrap_or(0);
                            let priming = if self.emitted_packets_in_run == 0 {
                                self.priming_samples
                            } else {
                                0
                            };
                            outputs.push(EncodedAacPacket {
                                track_id: self.track_id,
                                run_no: self.current_run_no,
                                pts_48k,
                                duration_48k: AAC_FRAME_SAMPLES,
                                priming_trim_samples: priming,
                                trailing_trim_samples: 0,
                                raw_aac,
                            });
                            self.next_output_pts_48k =
                                Some(pts_48k.saturating_add(u64::from(AAC_FRAME_SAMPLES)));
                            self.emitted_packets_in_run =
                                self.emitted_packets_in_run.saturating_add(1);
                        }
                    }
                    Ok(PullOutcome::GotPacket)
                }
                Err(e) if e.code() == HR_MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    Ok(PullOutcome::NeedMoreInput)
                }
                Err(e) if e.code() == HR_MF_E_TRANSFORM_STREAM_CHANGE => {
                    Ok(PullOutcome::StreamChange)
                }
                Err(e) => Err(AudioError::AacEncoderError(format!(
                    "ProcessOutput AAC (trilha {}) falhou: {e}",
                    self.track_id
                ))),
            }
        }
    }

    enum PullOutcome {
        GotPacket,
        NeedMoreInput,
        StreamChange,
    }

    impl AacTrackEncoder for MfAacEncoder {
        fn track_id(&self) -> u32 {
            self.track_id
        }

        fn audio_specific_config(&self) -> &[u8] {
            &self.audio_specific_config
        }

        fn priming_samples(&self) -> u32 {
            self.priming_samples
        }

        fn encode_pcm16_interleaved(
            &mut self,
            pcm16: &[i16],
            pts_48k: u64,
            run_no: u32,
        ) -> Result<Vec<EncodedAacPacket>, AudioError> {
            if pcm16.is_empty() {
                return Ok(Vec::new());
            }
            if pcm16.len() % AUDIO_CHANNELS != 0 {
                return Err(AudioError::InvalidConfig(
                    "buffer PCM16 estéreo deve ter contagem par de amostras".to_string(),
                ));
            }

            if self.next_output_pts_48k.is_none() {
                self.current_run_no = run_no;
                self.next_output_pts_48k = Some(pts_48k);
            } else if run_no != self.current_run_no {
                self.reset_for_new_run()?;
                self.current_run_no = run_no;
                self.next_output_pts_48k = Some(pts_48k);
            }

            let num_frames = (pcm16.len() / AUDIO_CHANNELS) as u64;
            let byte_len = pcm16.len() * std::mem::size_of::<i16>();

            let buffer: IMFMediaBuffer = unsafe {
                MFCreateMemoryBuffer(byte_len as u32).map_err(|e| {
                    AudioError::AacEncoderError(format!("MFCreateMemoryBuffer (PCM16) falhou: {e}"))
                })?
            };

            unsafe {
                let mut dst_ptr: *mut u8 = null_mut();
                buffer.Lock(&mut dst_ptr, None, None).map_err(|e| {
                    AudioError::AacEncoderError(format!("IMFMediaBuffer::Lock (PCM16) falhou: {e}"))
                })?;
                let src_bytes = std::slice::from_raw_parts(pcm16.as_ptr().cast::<u8>(), byte_len);
                std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), dst_ptr, byte_len);
                let _ = buffer.Unlock();
                buffer.SetCurrentLength(byte_len as u32).map_err(|e| {
                    AudioError::AacEncoderError(format!("SetCurrentLength (PCM16) falhou: {e}"))
                })?;
            }

            let sample: IMFSample = unsafe {
                MFCreateSample().map_err(|e| {
                    AudioError::AacEncoderError(format!("MFCreateSample (PCM16) falhou: {e}"))
                })?
            };
            let pts_100ns = ((u128::from(pts_48k) * u128::from(HNS_PER_SECOND as u64))
                / u128::from(AUDIO_SAMPLE_RATE_HZ)) as i64;
            let dur_100ns = ((u128::from(num_frames) * u128::from(HNS_PER_SECOND as u64))
                / u128::from(AUDIO_SAMPLE_RATE_HZ)) as i64;
            unsafe {
                sample.AddBuffer(&buffer).map_err(|e| {
                    AudioError::AacEncoderError(format!("AddBuffer (PCM16) falhou: {e}"))
                })?;
                let _ = sample.SetSampleTime(pts_100ns);
                let _ = sample.SetSampleDuration(dur_100ns.max(1));
            }

            let mut outputs = Vec::new();
            let mut fed = false;
            for _ in 0..4 {
                match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                    Ok(()) => {
                        fed = true;
                        break;
                    }
                    Err(e) if e.code() == HR_MF_E_NOTACCEPTING => {
                        self.drain_available_outputs(&mut outputs)?;
                    }
                    Err(e) => {
                        return Err(AudioError::AacEncoderError(format!(
                            "ProcessInput AAC (trilha {}) falhou: {e}",
                            self.track_id
                        )));
                    }
                }
            }
            if !fed {
                return Err(AudioError::AacEncoderError(format!(
                    "MFT AAC (trilha {}) permaneceu em MF_E_NOTACCEPTING após drenar saídas",
                    self.track_id
                )));
            }

            self.total_input_frames_in_run =
                self.total_input_frames_in_run.saturating_add(num_frames);
            self.drain_available_outputs(&mut outputs)?;
            Ok(outputs)
        }

        fn drain(&mut self) -> Result<Vec<EncodedAacPacket>, AudioError> {
            let mut outputs = Vec::new();
            if !self.streaming_started {
                return Ok(outputs);
            }
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
            self.drain_available_outputs(&mut outputs)?;

            // Calcula o padding final (trailing trim) relativo às amostras de entrada + priming.
            let total_output_frames =
                self.emitted_packets_in_run.saturating_mul(u64::from(AAC_FRAME_SAMPLES));
            let expected_with_priming = self
                .total_input_frames_in_run
                .saturating_add(u64::from(self.priming_samples));
            if total_output_frames > expected_with_priming {
                let pad = (total_output_frames - expected_with_priming).min(u64::from(u32::MAX)) as u32;
                if let Some(last) = outputs.last_mut() {
                    last.trailing_trim_samples = pad;
                }
            }
            Ok(outputs)
        }

        fn reset_for_new_run(&mut self) -> Result<(), AudioError> {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }
            self.next_output_pts_48k = None;
            self.total_input_frames_in_run = 0;
            self.emitted_packets_in_run = 0;
            self.streaming_started = true;
            Ok(())
        }
    }

    impl Drop for MfAacEncoder {
        fn drop(&mut self) {
            if self.streaming_started {
                unsafe {
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                }
            }
            if let Ok(shutdown) = windows::core::Interface::cast::<IMFShutdown>(&self.mft) {
                unsafe {
                    let _ = shutdown.Shutdown();
                }
            }
        }
    }

    fn build_pcm16_input_type(cfg: AacEncoderConfig) -> Result<IMFMediaType, AudioError> {
        let mt = unsafe {
            MFCreateMediaType()
                .map_err(|e| AudioError::AacEncoderError(format!("MFCreateMediaType falhou: {e}")))?
        };
        let block_align = u32::from(cfg.channels) * 2;
        let avg_bytes = cfg.sample_rate * block_align;
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .and_then(|_| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM))
                .and_then(|_| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
                .and_then(|_| mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(cfg.channels)))
                .and_then(|_| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, cfg.sample_rate))
                .and_then(|_| mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align))
                .and_then(|_| mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes))
                .map_err(|e| {
                    AudioError::AacEncoderError(format!(
                        "falha ao configurar IMFMediaType PCM16: {e}"
                    ))
                })?;
        }
        Ok(mt)
    }

    fn build_aac_output_type(cfg: AacEncoderConfig) -> Result<IMFMediaType, AudioError> {
        let mt = unsafe {
            MFCreateMediaType()
                .map_err(|e| AudioError::AacEncoderError(format!("MFCreateMediaType falhou: {e}")))?
        };
        unsafe {
            mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .and_then(|_| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC))
                .and_then(|_| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
                .and_then(|_| mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(cfg.channels)))
                .and_then(|_| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, cfg.sample_rate))
                .and_then(|_| {
                    mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, cfg.avg_bytes_per_second())
                })
                .and_then(|_| mt.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, cfg.payload_type))
                .and_then(|_| {
                    mt.SetUINT32(
                        &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
                        cfg.profile_level_indication,
                    )
                })
                .map_err(|e| {
                    AudioError::AacEncoderError(format!(
                        "falha ao configurar IMFMediaType AAC-LC: {e}"
                    ))
                })?;
        }
        Ok(mt)
    }

    fn read_audio_specific_config(
        mft: &IMFTransform,
        cfg: AacEncoderConfig,
    ) -> Result<Vec<u8>, AudioError> {
        if let Ok(cur_out) = unsafe { mft.GetOutputCurrentType(0) } {
            if let Ok(blob_len) = unsafe { cur_out.GetBlobSize(&MF_MT_USER_DATA) } {
                if blob_len > 0 && blob_len <= 512 {
                    let mut buf = vec![0u8; blob_len as usize];
                    if unsafe { cur_out.GetBlob(&MF_MT_USER_DATA, &mut buf, None) }.is_ok() {
                        if let Some(asc) = extract_aac_audio_specific_config(&buf) {
                            return Ok(asc);
                        }
                    }
                }
            }
        }
        build_aac_lc_audio_specific_config(cfg.sample_rate, cfg.channels)
    }

    fn extract_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, AudioError> {
        let buffer = unsafe {
            sample.ConvertToContiguousBuffer().map_err(|e| {
                AudioError::AacEncoderError(format!("ConvertToContiguousBuffer AAC falhou: {e}"))
            })?
        };
        let mut ptr: *mut u8 = null_mut();
        let mut len: u32 = 0;
        let bytes = unsafe {
            buffer
                .Lock(&mut ptr, None, Some(&mut len as *mut u32))
                .map_err(|e| {
                    AudioError::AacEncoderError(format!("IMFMediaBuffer::Lock (AAC out) falhou: {e}"))
                })?;
            let out = if !ptr.is_null() && len > 0 {
                std::slice::from_raw_parts(ptr, len as usize).to_vec()
            } else {
                Vec::new()
            };
            let _ = buffer.Unlock();
            out
        };
        Ok(bytes)
    }

    fn enumerate_aac_mfts(
        flags: MFT_ENUM_FLAG,
        output_type: &MFT_REGISTER_TYPE_INFO,
    ) -> Vec<IMFActivate> {
        let mut raw_array: *mut Option<IMFActivate> = null_mut();
        let mut count: u32 = 0;
        let res = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                flags,
                None,
                Some(output_type as *const MFT_REGISTER_TYPE_INFO),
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
                if let Some(act) = std::ptr::read(raw_array.add(i)) {
                    out.push(act);
                }
            }
            CoTaskMemFree(Some(raw_array.cast::<c_void>()));
        }
        out
    }

    fn read_friendly_name(activate: &IMFActivate) -> Option<String> {
        let mut pwstr = PWSTR::null();
        let mut len: u32 = 0;
        unsafe {
            activate
                .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut len)
                .ok()?;
            let result = pwstr.to_string().ok();
            if !pwstr.0.is_null() {
                CoTaskMemFree(Some(pwstr.0.cast::<c_void>()));
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_extracts_standard_48khz_stereo_aac_lc_asc() {
        let asc = build_aac_lc_audio_specific_config(48_000, 2).unwrap();
        assert_eq!(asc, vec![0x11, 0x90]);

        // Simula MF_MT_USER_DATA com 12 bytes de HEAACWAVEINFO + [0x11, 0x90].
        let mut user_data = vec![0u8; 12];
        user_data.extend_from_slice(&[0x11, 0x90]);
        assert_eq!(
            extract_aac_audio_specific_config(&user_data),
            Some(vec![0x11, 0x90])
        );
    }
}
