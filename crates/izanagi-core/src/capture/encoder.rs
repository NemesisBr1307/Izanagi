use crate::capture::types::{CaptureError, EncoderMode};
use crate::engine::config::AppConfig;
use serde::{Deserialize, Serialize};

/// Duração padrão de GOP fechado alinhado ao tamanho do segmento `.m4s` (~5 segundos).
pub const DEFAULT_SEGMENT_DURATION_SECS: u32 = 5;
/// Bitrate padrão H.264/AVC (12 Mbps).
pub const DEFAULT_H264_BITRATE_BPS: u32 = 12_000_000;
/// Limite inferior de bitrate H.264 configurável (500 kbps).
pub const MIN_H264_BITRATE_BPS: u32 = 500_000;
/// Limite superior de bitrate H.264 configurável (100 Mbps).
pub const MAX_H264_BITRATE_BPS: u32 = 100_000_000;

/// Configuração do codificador H.264/AVC via Media Foundation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct H264EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub segment_duration_secs: u32,
    /// Fallback por software é estritamente opt-in (`false` por padrão; nunca silencioso).
    pub allow_software_fallback: bool,
    pub low_latency: bool,
}

impl H264EncoderConfig {
    pub fn from_app_config(cfg: &AppConfig, width: u32, height: u32) -> Self {
        let bitrate = cfg
            .video_bitrate_bps
            .clamp(u64::from(MIN_H264_BITRATE_BPS), u64::from(MAX_H264_BITRATE_BPS))
            as u32;
        Self {
            width: width & !1,
            height: height & !1,
            fps: cfg.fps.max(1),
            bitrate_bps: bitrate,
            segment_duration_secs: DEFAULT_SEGMENT_DURATION_SECS,
            allow_software_fallback: cfg.allow_software_h264,
            low_latency: true,
        }
    }

    /// Tamanho de GOP fechado alinhado ao tamanho de segmento (`fps * segment_duration_secs`).
    pub fn gop_frames(&self) -> u32 {
        self.fps
            .max(1)
            .saturating_mul(self.segment_duration_secs.max(1))
    }

    pub fn validate(&self) -> Result<(), CaptureError> {
        if self.width < 64 || self.height < 64 || self.width % 2 != 0 || self.height % 2 != 0 {
            return Err(CaptureError::MediaFoundationUnavailable(format!(
                "dimensões inválidas para encoder H.264 NV12 (pares e >= 64): {}x{}",
                self.width, self.height
            )));
        }
        if self.fps == 0 || self.fps > 240 {
            return Err(CaptureError::MediaFoundationUnavailable(format!(
                "FPS fora da faixa suportada (1..=240): {}",
                self.fps
            )));
        }
        if self.bitrate_bps < MIN_H264_BITRATE_BPS || self.bitrate_bps > MAX_H264_BITRATE_BPS {
            return Err(CaptureError::MediaFoundationUnavailable(format!(
                "bitrate H.264 fora da faixa ({MIN_H264_BITRATE_BPS}..={MAX_H264_BITRATE_BPS}): {}",
                self.bitrate_bps
            )));
        }
        if self.segment_duration_secs == 0 || self.segment_duration_secs > 30 {
            return Err(CaptureError::MediaFoundationUnavailable(format!(
                "duração de segmento/GOP inválida: {}s",
                self.segment_duration_secs
            )));
        }
        Ok(())
    }
}

/// Metadados ativos do encoder H.264 instanciado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct H264EncoderInfo {
    pub name: String,
    pub mode: EncoderMode,
    pub is_async: bool,
    pub d3d11_aware: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub gop_frames: u32,
}

/// Pacote H.264 codificado em Annex-B retornado pelo MFT do Media Foundation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedH264Packet {
    pub annex_b: Vec<u8>,
    pub pts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
}

/// Candidato ordenado de MFT H.264 selecionado pela política de hardware + fallback opt-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderCandidate {
    pub name: String,
    pub mode: EncoderMode,
    pub vendor_match: bool,
}

/// Verifica se o nome amigável do MFT corresponde ao fabricante PCI da GPU D3D11 ativa.
pub fn mft_matches_vendor(mft_name: &str, vendor_id: u32) -> bool {
    let lower = mft_name.to_ascii_lowercase();
    match vendor_id {
        0x10DE => lower.contains("nvidia") || lower.contains("nvenc"),
        0x1002 | 0x1022 => {
            lower.contains("amd") || lower.contains("amf") || lower.contains("radeon")
        }
        0x8086 => {
            lower.contains("intel")
                || lower.contains("qsv")
                || lower.contains("quick sync")
                || lower.contains("quicksync")
        }
        _ => false,
    }
}

/// Política determinística de seleção do encoder H.264:
/// 1) Prioriza MFTs de hardware cujo fabricante corresponde ao adaptador D3D11 ativo.
/// 2) Em seguida considera outros MFTs de hardware disponíveis.
/// 3) **Nunca** recorre silenciosamente a software: candidatos de software só entram na fila
///    quando `allow_software_fallback == true`.
pub fn select_h264_encoder_candidates(
    hw_names: &[String],
    sw_names: &[String],
    device_vendor_id: u32,
    allow_software_fallback: bool,
) -> Result<Vec<EncoderCandidate>, CaptureError> {
    let mut ranked = Vec::new();

    for name in hw_names {
        if mft_matches_vendor(name, device_vendor_id) {
            ranked.push(EncoderCandidate {
                name: name.clone(),
                mode: EncoderMode::Hardware,
                vendor_match: true,
            });
        }
    }
    for name in hw_names {
        if !mft_matches_vendor(name, device_vendor_id) {
            ranked.push(EncoderCandidate {
                name: name.clone(),
                mode: EncoderMode::Hardware,
                vendor_match: false,
            });
        }
    }

    if allow_software_fallback {
        for name in sw_names {
            ranked.push(EncoderCandidate {
                name: name.clone(),
                mode: EncoderMode::Software,
                vendor_match: false,
            });
        }
    }

    if ranked.is_empty() {
        let reason = if !allow_software_fallback {
            "nenhum encoder H.264 de hardware disponível e fallback por software não foi habilitado explicitamente (allow_software_h264=false)"
        } else {
            "nenhum encoder H.264 (hardware ou software) disponível via Media Foundation"
        };
        return Err(CaptureError::MediaFoundationUnavailable(reason.to_string()));
    }

    Ok(ranked)
}

#[cfg(not(windows))]
#[derive(Debug)]
pub struct MfH264Encoder {
    info: H264EncoderInfo,
}

#[cfg(not(windows))]
impl MfH264Encoder {
    pub fn info(&self) -> &H264EncoderInfo {
        &self.info
    }

    pub fn cached_sps_pps(&self) -> Option<(&[u8], &[u8])> {
        None
    }

    pub fn drain(&mut self) -> Result<Vec<EncodedH264Packet>, CaptureError> {
        Err(CaptureError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
pub use win_mf::MfH264Encoder;

#[cfg(windows)]
mod win_mf {
    use super::{
        select_h264_encoder_candidates, EncodedH264Packet, H264EncoderConfig, H264EncoderInfo,
    };
    use crate::capture::types::{CaptureError, EncoderMode};
    use crate::media::samples::{
        extract_sps_pps_from_annex_b, parse_annex_b_nalus, prepend_annex_b_sps_pps_if_missing,
        NAL_TYPE_IDR_SLICE,
    };
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::ptr::null_mut;
    use std::thread;
    use std::time::{Duration, Instant};
    use windows::core::{Interface, GUID, HRESULT, PWSTR};
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
        D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::{Common::DXGI_FORMAT_NV12, IDXGIDevice};
    use windows::Win32::Media::MediaFoundation::{
        ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
        IMFMediaType, IMFSample, IMFShutdown, IMFTransform, MFCreateDXGIDeviceManager,
        MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
        MFShutdown, MFStartup, MFTEnumEx,
        CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonLowLatency,
        CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
        CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
        MFMediaType_Video, MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_DRAIN,
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO,
        MFVideoFormat_H264, MFVideoFormat_NV12, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
        MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
        MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
        MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFSampleExtension_CleanPoint,
    };
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Variant::{VT_BOOL, VT_UI4};

    /// Layout ABI idêntico ao `VARIANT` (`OAIdl.h`, 24 bytes / align 8 em x64) para valores
    /// escalares (`VT_UI4` e `VT_BOOL`) passados a `ICodecAPI::SetValue`.
    #[repr(C)]
    struct RawCodecVariant {
        vt: u16,
        w_reserved1: u16,
        w_reserved2: u16,
        w_reserved3: u16,
        val_lo: u64,
        val_hi: u64,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(std::mem::size_of::<RawCodecVariant>() == 24);
        assert!(std::mem::align_of::<RawCodecVariant>() == 8);
    };

    impl RawCodecVariant {
        const fn from_u32(val: u32) -> Self {
            Self {
                vt: VT_UI4.0,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                val_lo: val as u64,
                val_hi: 0,
            }
        }

        const fn from_bool(val: bool) -> Self {
            Self {
                vt: VT_BOOL.0,
                w_reserved1: 0,
                w_reserved2: 0,
                w_reserved3: 0,
                // VARIANT_TRUE = -1i16 (0xFFFF), VARIANT_FALSE = 0i16.
                val_lo: if val { 0xFFFF } else { 0 },
                val_hi: 0,
            }
        }
    }

    #[inline]
    fn cast_variant_ptr<T>(raw: &RawCodecVariant) -> *const T {
        assert_eq!(
            std::mem::size_of::<RawCodecVariant>(),
            std::mem::size_of::<T>(),
            "tamanho ABI de RawCodecVariant deve coincidir com VARIANT"
        );
        assert_eq!(
            std::mem::align_of::<RawCodecVariant>(),
            std::mem::align_of::<T>(),
            "alinhamento ABI de RawCodecVariant deve coincidir com VARIANT"
        );
        (raw as *const RawCodecVariant).cast::<T>()
    }

    // Constantes HRESULT e MediaEventType estáveis da ABI do Windows Media Foundation (`mferror.h` / `mfobjects.h`).
    const HR_MF_E_TRANSFORM_NEED_MORE_INPUT: HRESULT = HRESULT(0xC00D_6D72_u32 as i32);
    const HR_MF_E_TRANSFORM_STREAM_CHANGE: HRESULT = HRESULT(0xC00D_6D61_u32 as i32);
    const HR_MF_E_NO_EVENTS_AVAILABLE: HRESULT = HRESULT(0xC00D_3E80_u32 as i32);
    const HR_MF_E_NOTACCEPTING: HRESULT = HRESULT(0xC00D_36B5_u32 as i32);

    const ME_ERROR: u32 = 2;
    const ME_TRANSFORM_NEED_INPUT: u32 = 601;
    const ME_TRANSFORM_HAVE_OUTPUT: u32 = 602;
    const ME_TRANSFORM_DRAIN_COMPLETE: u32 = 603;

    // Constantes numéricas da ABI Media Foundation para evitar divergências de newtype entre versões.
    const MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG: u32 = 0x0000_0100;
    const MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG: u32 = 0x0000_0200;
    const MF_VIDEO_INTERLACE_PROGRESSIVE: u32 = 2;
    const AVENC_RATE_CONTROL_CBR: u32 = 0;
    const AVENC_H264_PROFILE_BASE: u32 = 66;
    const AVENC_H264_PROFILE_MAIN: u32 = 77;
    const AVENC_H264_PROFILE_HIGH: u32 = 100;

    /// Escopo RAII de `MFStartup`/`MFShutdown`. Deve permanecer como ÚLTIMO campo da struct
    /// para garantir que todas as interfaces COM do MF sejam liberadas antes de `MFShutdown`.
    struct MfScope;

    impl MfScope {
        fn startup() -> Result<Self, CaptureError> {
            unsafe {
                MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!("MFStartup falhou: {e}"))
                })?;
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

    /// Codificador H.264/AVC nativo em Rust via Media Foundation (`IMFTransform` + `IMFDXGIDeviceManager`).
    pub struct MfH264Encoder {
        info: H264EncoderInfo,
        config: H264EncoderConfig,
        d3d_device: ID3D11Device,
        d3d_context: ID3D11DeviceContext,
        mft: IMFTransform,
        event_gen: Option<IMFMediaEventGenerator>,
        codec_api: Option<ICodecAPI>,
        _dxgi_mgr: Option<IMFDXGIDeviceManager>,
        staging_nv12: Option<ID3D11Texture2D>,
        mft_provides_output_samples: bool,
        output_buffer_size: u32,
        pending_need_input: u32,
        cached_sps: Option<Vec<u8>>,
        cached_pps: Option<Vec<u8>>,
        streaming_started: bool,
        // ÚLTIMO campo para drop order seguro (todas as referências COM são liberadas antes de MFShutdown).
        _mf_scope: MfScope,
    }

    impl MfH264Encoder {
        /// Inicializa o encoder H.264/AVC no mesmo `ID3D11Device` do D3D11 Video Processor (B5),
        /// aplicando política estrita de hardware com fallback por software apenas opt-in.
        pub fn new(
            d3d_device: ID3D11Device,
            d3d_context: ID3D11DeviceContext,
            config: H264EncoderConfig,
        ) -> Result<Self, CaptureError> {
            config.validate()?;
            let mf_scope = MfScope::startup()?;

            let device_vendor_id = query_d3d_device_vendor_id(&d3d_device);

            let hw_activates = enumerate_hw_h264_mfts();
            let sw_activates = if config.allow_software_fallback {
                enumerate_sw_h264_mfts()
            } else {
                Vec::new()
            };

            let hw_names: Vec<String> = hw_activates
                .iter()
                .map(|a| read_friendly_name(a).unwrap_or_else(|| "H.264 HW MFT".to_string()))
                .collect();
            let sw_names: Vec<String> = sw_activates
                .iter()
                .map(|a| read_friendly_name(a).unwrap_or_else(|| "H.264 SW MFT".to_string()))
                .collect();

            // Aplica a política determinística de seleção (rejeita quando não há HW e opt-in=false).
            let ordered_candidates = select_h264_encoder_candidates(
                &hw_names,
                &sw_names,
                device_vendor_id,
                config.allow_software_fallback,
            )?;

            // Monta lista paralela de `(IMFActivate, name, mode, vendor_match)` na mesma ordem.
            let mut activation_queue: Vec<(IMFActivate, String, EncoderMode, bool)> = Vec::new();
            for cand in &ordered_candidates {
                match cand.mode {
                    EncoderMode::Hardware => {
                        if let Some(pos) = hw_names.iter().position(|n| n == &cand.name) {
                            activation_queue.push((
                                hw_activates[pos].clone(),
                                cand.name.clone(),
                                EncoderMode::Hardware,
                                cand.vendor_match,
                            ));
                        }
                    }
                    EncoderMode::Software if config.allow_software_fallback => {
                        if let Some(pos) = sw_names.iter().position(|n| n == &cand.name) {
                            activation_queue.push((
                                sw_activates[pos].clone(),
                                cand.name.clone(),
                                EncoderMode::Software,
                                false,
                            ));
                        }
                    }
                    _ => {}
                }
            }

            let mut last_error = String::new();
            for (activate, name, mode, vendor_match) in activation_queue {
                match Self::try_activate_candidate(
                    &activate,
                    &name,
                    mode,
                    vendor_match,
                    device_vendor_id,
                    &d3d_device,
                    &d3d_context,
                    &config,
                ) {
                    Ok(mut state) => {
                        state._mf_scope = Some(mf_scope);
                        return Ok(state.into_encoder());
                    }
                    Err(err) => {
                        last_error = format!("{name}: {err}");
                    }
                }
            }

            Err(CaptureError::MediaFoundationUnavailable(format!(
                "nenhum MFT H.264 pôde ser configurado ({last_error})"
            )))
        }

        pub fn info(&self) -> &H264EncoderInfo {
            &self.info
        }

        pub fn cached_sps_pps(&self) -> Option<(&[u8], &[u8])> {
            match (&self.cached_sps, &self.cached_pps) {
                (Some(sps), Some(pps)) => Some((sps.as_slice(), pps.as_slice())),
                _ => None,
            }
        }

        /// Codifica uma superfície GPU `NV12` (`ID3D11Texture2D` vinda do D3D11 Video Processor)
        /// e retorna os pacotes H.264 Annex-B produzidos. Quando `force_keyframe == true`,
        /// aciona `CODECAPI_AVEncVideoForceKeyFrame = 1` imediatamente antes de `ProcessInput`.
        pub fn encode_nv12_texture(
            &mut self,
            nv12_tex: &ID3D11Texture2D,
            pts_100ns: i64,
            duration_100ns: i64,
            force_keyframe: bool,
        ) -> Result<Vec<EncodedH264Packet>, CaptureError> {
            let sample = self.build_input_sample(nv12_tex, pts_100ns, duration_100ns)?;
            let mut outputs = Vec::new();

            if self.info.is_async {
                self.encode_sample_async(&sample, force_keyframe, &mut outputs)?;
            } else {
                self.encode_sample_sync(&sample, force_keyframe, &mut outputs)?;
            }

            Ok(outputs)
        }

        /// Aciona `MFT_MESSAGE_NOTIFY_END_OF_STREAM` e `MFT_MESSAGE_COMMAND_DRAIN`, drenando
        /// todos os pacotes H.264 ainda retidos no pipeline interno do MFT.
        pub fn drain(&mut self) -> Result<Vec<EncodedH264Packet>, CaptureError> {
            let mut outputs = Vec::new();
            if !self.streaming_started {
                return Ok(outputs);
            }

            unsafe {
                let _ = self
                    .mft
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }

            if self.info.is_async {
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    match self.poll_async_event(&mut outputs)? {
                        AsyncPollOutcome::DrainComplete => break,
                        AsyncPollOutcome::EventProcessed => {}
                        AsyncPollOutcome::NoEvent => {
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                }
            } else {
                loop {
                    match self.pull_output_sample(&mut outputs)? {
                        PullOutputOutcome::GotSample => {}
                        PullOutputOutcome::NeedMoreInput => break,
                        PullOutputOutcome::StreamChange => {
                            self.handle_stream_change()?;
                        }
                    }
                }
            }

            Ok(outputs)
        }

        /// Reinicia o fluxo interno (flush) após pausa/troca de segmento se necessário.
        pub fn flush(&mut self) -> Result<(), CaptureError> {
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
            self.pending_need_input = 0;
            Ok(())
        }

        fn build_input_sample(
            &mut self,
            nv12_tex: &ID3D11Texture2D,
            pts_100ns: i64,
            duration_100ns: i64,
        ) -> Result<IMFSample, CaptureError> {
            let buffer: IMFMediaBuffer = if self.info.d3d11_aware {
                unsafe {
                    self.d3d_context.Flush();
                    MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, nv12_tex, 0, false).map_err(
                        |e| {
                            CaptureError::MediaFoundationUnavailable(format!(
                                "MFCreateDXGISurfaceBuffer falhou: {e}"
                            ))
                        },
                    )?
                }
            } else {
                self.copy_nv12_to_cpu_buffer(nv12_tex)?
            };

            let sample: IMFSample = unsafe {
                MFCreateSample().map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!("MFCreateSample falhou: {e}"))
                })?
            };

            unsafe {
                sample.AddBuffer(&buffer).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "IMFSample::AddBuffer falhou: {e}"
                    ))
                })?;
                sample.SetSampleTime(pts_100ns).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!("SetSampleTime falhou: {e}"))
                })?;
                sample.SetSampleDuration(duration_100ns.max(1)).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "SetSampleDuration falhou: {e}"
                    ))
                })?;
            }

            Ok(sample)
        }

        /// Caminho de cópia para memória de sistema usado exclusivamente quando um MFT não-D3D11
        /// (ex.: fallback por software opt-in) é selecionado explicitamente.
        fn copy_nv12_to_cpu_buffer(
            &mut self,
            nv12_tex: &ID3D11Texture2D,
        ) -> Result<IMFMediaBuffer, CaptureError> {
            let w = self.config.width;
            let h = self.config.height;

            if self.staging_nv12.is_none() {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_NV12,
                    SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging: Option<ID3D11Texture2D> = None;
                unsafe {
                    self.d3d_device
                        .CreateTexture2D(&desc, None, Some(&mut staging))
                        .map_err(|e| {
                            CaptureError::MediaFoundationUnavailable(format!(
                                "CreateTexture2D staging NV12 falhou: {e}"
                            ))
                        })?;
                }
                self.staging_nv12 = staging;
            }

            let staging = self.staging_nv12.as_ref().ok_or_else(|| {
                CaptureError::MediaFoundationUnavailable("staging NV12 indisponível".to_string())
            })?;

            let nv12_size = (w as usize)
                .checked_mul(h as usize)
                .and_then(|y| y.checked_mul(3))
                .map(|v| v / 2)
                .ok_or_else(|| {
                    CaptureError::MediaFoundationUnavailable("overflow no tamanho NV12".to_string())
                })?;

            let buffer: IMFMediaBuffer = unsafe {
                MFCreateMemoryBuffer(nv12_size as u32).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "MFCreateMemoryBuffer falhou: {e}"
                    ))
                })?
            };

            let staging_res: ID3D11Resource = staging.cast().map_err(|e| {
                CaptureError::MediaFoundationUnavailable(format!(
                    "cast staging NV12 para ID3D11Resource falhou: {e}"
                ))
            })?;
            let src_res: ID3D11Resource = nv12_tex.cast().map_err(|e| {
                CaptureError::MediaFoundationUnavailable(format!(
                    "cast textura NV12 para ID3D11Resource falhou: {e}"
                ))
            })?;

            unsafe {
                self.d3d_context.CopyResource(&staging_res, &src_res);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.d3d_context
                    .Map(
                        &staging_res,
                        0,
                        D3D11_MAP_READ,
                        0,
                        Some(&mut mapped as *mut D3D11_MAPPED_SUBRESOURCE),
                    )
                    .map_err(|e| {
                        CaptureError::MediaFoundationUnavailable(format!(
                            "Map staging NV12 falhou: {e}"
                        ))
                    })?;

                let mut dst_ptr: *mut u8 = null_mut();
                let lock_res = buffer.Lock(&mut dst_ptr, None, None);
                if let Err(err) = lock_res {
                    self.d3d_context.Unmap(&staging_res, 0);
                    return Err(CaptureError::MediaFoundationUnavailable(format!(
                        "IMFMediaBuffer::Lock falhou: {err}"
                    )));
                }

                let src_base = mapped.pData as *const u8;
                let src_pitch = mapped.RowPitch as usize;
                let row_bytes = w as usize;
                let y_rows = h as usize;
                let uv_rows = (h / 2) as usize;

                // Copia plano Y.
                for row in 0..y_rows {
                    std::ptr::copy_nonoverlapping(
                        src_base.add(row * src_pitch),
                        dst_ptr.add(row * row_bytes),
                        row_bytes,
                    );
                }
                // Copia plano UV entrelaçado.
                let dst_uv = dst_ptr.add(y_rows * row_bytes);
                let src_uv = src_base.add(y_rows * src_pitch);
                for row in 0..uv_rows {
                    std::ptr::copy_nonoverlapping(
                        src_uv.add(row * src_pitch),
                        dst_uv.add(row * row_bytes),
                        row_bytes,
                    );
                }

                let _ = buffer.Unlock();
                self.d3d_context.Unmap(&staging_res, 0);
                buffer.SetCurrentLength(nv12_size as u32).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "SetCurrentLength NV12 falhou: {e}"
                    ))
                })?;
            }

            Ok(buffer)
        }

        fn apply_force_keyframe(&self) {
            if let Some(ref codec_api) = self.codec_api {
                let var = RawCodecVariant::from_u32(1);
                unsafe {
                    let _ = codec_api
                        .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, cast_variant_ptr(&var));
                }
            }
        }

        fn encode_sample_sync(
            &mut self,
            sample: &IMFSample,
            force_keyframe: bool,
            outputs: &mut Vec<EncodedH264Packet>,
        ) -> Result<(), CaptureError> {
            if force_keyframe {
                self.apply_force_keyframe();
            }

            let mut fed = false;
            for _ in 0..4 {
                let res = unsafe { self.mft.ProcessInput(0, sample, 0) };
                match res {
                    Ok(()) => {
                        fed = true;
                        break;
                    }
                    Err(err) if err.code() == HR_MF_E_NOTACCEPTING => {
                        // Drena saídas pendentes antes de tentar alimentar novamente.
                        self.drain_available_sync_outputs(outputs)?;
                    }
                    Err(err) => {
                        return Err(CaptureError::MediaFoundationUnavailable(format!(
                            "ProcessInput (sync) falhou: {err}"
                        )));
                    }
                }
            }

            if !fed {
                return Err(CaptureError::MediaFoundationUnavailable(
                    "MFT sync continuou em MF_E_NOTACCEPTING após drenar saídas".to_string(),
                ));
            }

            self.drain_available_sync_outputs(outputs)
        }

        fn drain_available_sync_outputs(
            &mut self,
            outputs: &mut Vec<EncodedH264Packet>,
        ) -> Result<(), CaptureError> {
            loop {
                match self.pull_output_sample(outputs)? {
                    PullOutputOutcome::GotSample => {}
                    PullOutputOutcome::NeedMoreInput => break,
                    PullOutputOutcome::StreamChange => {
                        self.handle_stream_change()?;
                    }
                }
            }
            Ok(())
        }

        fn encode_sample_async(
            &mut self,
            sample: &IMFSample,
            force_keyframe: bool,
            outputs: &mut Vec<EncodedH264Packet>,
        ) -> Result<(), CaptureError> {
            // Aguarda um evento METransformNeedInput (drenando METransformHaveOutput enquanto espera).
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.pending_need_input == 0 {
                if Instant::now() >= deadline {
                    return Err(CaptureError::MediaFoundationUnavailable(
                        "timeout aguardando METransformNeedInput do MFT H.264 assíncrono"
                            .to_string(),
                    ));
                }
                match self.poll_async_event(outputs)? {
                    AsyncPollOutcome::EventProcessed => {}
                    AsyncPollOutcome::DrainComplete => break,
                    AsyncPollOutcome::NoEvent => thread::sleep(Duration::from_millis(1)),
                }
            }

            if self.pending_need_input > 0 {
                self.pending_need_input -= 1;
            }

            if force_keyframe {
                self.apply_force_keyframe();
            }

            unsafe {
                self.mft.ProcessInput(0, sample, 0).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "ProcessInput (async) falhou: {e}"
                    ))
                })?;
            }

            // Drena imediatamente todos os eventos já prontos na fila sem bloquear.
            while matches!(
                self.poll_async_event(outputs)?,
                AsyncPollOutcome::EventProcessed
            ) {}

            Ok(())
        }

        fn poll_async_event(
            &mut self,
            outputs: &mut Vec<EncodedH264Packet>,
        ) -> Result<AsyncPollOutcome, CaptureError> {
            let Some(ref event_gen) = self.event_gen else {
                return Ok(AsyncPollOutcome::NoEvent);
            };

            let event = match unsafe {
                event_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(1))
            } {
                Ok(ev) => ev,
                Err(err) if err.code() == HR_MF_E_NO_EVENTS_AVAILABLE => {
                    return Ok(AsyncPollOutcome::NoEvent);
                }
                Err(err) => {
                    return Err(CaptureError::MediaFoundationUnavailable(format!(
                        "IMFMediaEventGenerator::GetEvent falhou: {err}"
                    )));
                }
            };

            let ev_type = unsafe {
                event.GetType().map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "IMFMediaEvent::GetType falhou: {e}"
                    ))
                })?
            };

            match ev_type {
                ME_TRANSFORM_NEED_INPUT => {
                    self.pending_need_input = self.pending_need_input.saturating_add(1);
                    Ok(AsyncPollOutcome::EventProcessed)
                }
                ME_TRANSFORM_HAVE_OUTPUT => {
                    match self.pull_output_sample(outputs)? {
                        PullOutputOutcome::GotSample | PullOutputOutcome::NeedMoreInput => {}
                        PullOutputOutcome::StreamChange => {
                            self.handle_stream_change()?;
                        }
                    }
                    Ok(AsyncPollOutcome::EventProcessed)
                }
                ME_TRANSFORM_DRAIN_COMPLETE => Ok(AsyncPollOutcome::DrainComplete),
                ME_ERROR => {
                    let status = unsafe { event.GetStatus().unwrap_or(HRESULT(-1)) };
                    Err(CaptureError::MediaFoundationUnavailable(format!(
                        "MFT assíncrono reportou MEError (0x{:08X})",
                        status.0 as u32
                    )))
                }
                _ => Ok(AsyncPollOutcome::EventProcessed),
            }
        }

        fn pull_output_sample(
            &mut self,
            outputs: &mut Vec<EncodedH264Packet>,
        ) -> Result<PullOutputOutcome, CaptureError> {
            let provided_sample: Option<IMFSample> = if self.mft_provides_output_samples {
                None
            } else {
                let sample = unsafe {
                    MFCreateSample().map_err(|e| {
                        CaptureError::MediaFoundationUnavailable(format!(
                            "MFCreateSample (output) falhou: {e}"
                        ))
                    })?
                };
                let alloc_size = self.output_buffer_size.max(512 * 1024);
                let buf = unsafe {
                    MFCreateMemoryBuffer(alloc_size).map_err(|e| {
                        CaptureError::MediaFoundationUnavailable(format!(
                            "MFCreateMemoryBuffer (output) falhou: {e}"
                        ))
                    })?
                };
                unsafe {
                    sample.AddBuffer(&buf).map_err(|e| {
                        CaptureError::MediaFoundationUnavailable(format!(
                            "AddBuffer (output) falhou: {e}"
                        ))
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

            // Extrai sempre `pSample` e `pEvents` do `ManuallyDrop` para nunca vazar contadores COM.
            let sample_out = unsafe { ManuallyDrop::into_inner(std::ptr::read(&out_bufs[0].pSample)) };
            let _events_out =
                unsafe { ManuallyDrop::into_inner(std::ptr::read(&out_bufs[0].pEvents)) };

            match res {
                Ok(()) => {
                    if let Some(sample) = sample_out {
                        if let Some(pkt) = self.extract_packet_from_sample(&sample)? {
                            outputs.push(pkt);
                        }
                    }
                    Ok(PullOutputOutcome::GotSample)
                }
                Err(err) if err.code() == HR_MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    Ok(PullOutputOutcome::NeedMoreInput)
                }
                Err(err) if err.code() == HR_MF_E_TRANSFORM_STREAM_CHANGE => {
                    Ok(PullOutputOutcome::StreamChange)
                }
                Err(err) => Err(CaptureError::MediaFoundationUnavailable(format!(
                    "IMFTransform::ProcessOutput falhou: {err}"
                ))),
            }
        }

        fn handle_stream_change(&mut self) -> Result<(), CaptureError> {
            unsafe {
                let new_out_type = self.mft.GetOutputAvailableType(0, 0).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "GetOutputAvailableType após STREAM_CHANGE falhou: {e}"
                    ))
                })?;
                self.mft.SetOutputType(0, &new_out_type, 0).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "SetOutputType após STREAM_CHANGE falhou: {e}"
                    ))
                })?;

                if let Ok(out_info) = self.mft.GetOutputStreamInfo(0) {
                    self.mft_provides_output_samples = (out_info.dwFlags
                        & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG
                            | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG))
                        != 0;
                    self.output_buffer_size = out_info.cbSize;
                }

                self.refresh_sequence_header_cache();
            }
            Ok(())
        }

        fn extract_packet_from_sample(
            &mut self,
            sample: &IMFSample,
        ) -> Result<Option<EncodedH264Packet>, CaptureError> {
            let buffer = unsafe {
                sample.ConvertToContiguousBuffer().map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "ConvertToContiguousBuffer falhou: {e}"
                    ))
                })?
            };

            let mut data_ptr: *mut u8 = null_mut();
            let mut current_len: u32 = 0;
            let raw_bytes = unsafe {
                buffer
                    .Lock(&mut data_ptr, None, Some(&mut current_len as *mut u32))
                    .map_err(|e| {
                        CaptureError::MediaFoundationUnavailable(format!(
                            "IMFMediaBuffer::Lock (output) falhou: {e}"
                        ))
                    })?;
                let bytes = if !data_ptr.is_null() && current_len > 0 {
                    std::slice::from_raw_parts(data_ptr, current_len as usize).to_vec()
                } else {
                    Vec::new()
                };
                let _ = buffer.Unlock();
                bytes
            };

            if raw_bytes.is_empty() {
                return Ok(None);
            }

            let pts_100ns = unsafe { sample.GetSampleTime().unwrap_or(0) };
            let duration_100ns = unsafe { sample.GetSampleDuration().unwrap_or(0) };
            let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) }
                != 0;

            let (sps, pps) = extract_sps_pps_from_annex_b(&raw_bytes);
            if let Some(s) = sps {
                self.cached_sps = Some(s);
            }
            if let Some(p) = pps {
                self.cached_pps = Some(p);
            }

            let has_idr_nal = parse_annex_b_nalus(&raw_bytes)
                .iter()
                .any(|n| n.nal_type == NAL_TYPE_IDR_SLICE);
            let is_keyframe = clean_point || has_idr_nal;

            let annex_b = if is_keyframe {
                match (&self.cached_sps, &self.cached_pps) {
                    (Some(s), Some(p)) => prepend_annex_b_sps_pps_if_missing(&raw_bytes, s, p),
                    _ => raw_bytes,
                }
            } else {
                raw_bytes
            };

            Ok(Some(EncodedH264Packet {
                annex_b,
                pts_100ns,
                duration_100ns,
                is_keyframe,
            }))
        }

        fn refresh_sequence_header_cache(&mut self) {
            if let Ok(cur_out) = unsafe { self.mft.GetOutputCurrentType(0) } {
                if let Some((sps, pps)) = extract_sequence_header_from_media_type(&cur_out) {
                    self.cached_sps = Some(sps);
                    self.cached_pps = Some(pps);
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn try_activate_candidate(
            activate: &IMFActivate,
            name: &str,
            mode: EncoderMode,
            vendor_match: bool,
            device_vendor_id: u32,
            d3d_device: &ID3D11Device,
            d3d_context: &ID3D11DeviceContext,
            config: &H264EncoderConfig,
        ) -> Result<CandidateBuildState, CaptureError> {
            let mft: IMFTransform = unsafe {
                activate.ActivateObject::<IMFTransform>().map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!("ActivateObject falhou: {e}"))
                })?
            };

            let mut is_async = false;
            let mut d3d11_aware = false;
            if let Ok(attrs) = unsafe { mft.GetAttributes() } {
                let async_flag = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) };
                if async_flag != 0 {
                    is_async = true;
                    unsafe {
                        let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                    }
                }
                let d3d_flag = unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) };
                if d3d_flag != 0 && mode == EncoderMode::Hardware {
                    // Só vincula IMFDXGIDeviceManager se o MFT for do mesmo fabricante da GPU ativa
                    // (ou se o fabricante não pôde ser identificado).
                    if vendor_match || device_vendor_id == 0 {
                        d3d11_aware = true;
                    }
                }
            }

            let mut dxgi_mgr: Option<IMFDXGIDeviceManager> = None;
            if d3d11_aware {
                let mut reset_token: u32 = 0;
                let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
                let mgr_res = unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt) };
                if mgr_res.is_ok() {
                    if let Some(mgr) = mgr_opt {
                        let reset_ok = unsafe { mgr.ResetDevice(d3d_device, reset_token).is_ok() };
                        if reset_ok {
                            let set_ok = unsafe {
                                mft.ProcessMessage(
                                    MFT_MESSAGE_SET_D3D_MANAGER,
                                    mgr.as_raw() as usize,
                                )
                                .is_ok()
                            };
                            if set_ok {
                                dxgi_mgr = Some(mgr);
                            } else {
                                d3d11_aware = false;
                            }
                        } else {
                            d3d11_aware = false;
                        }
                    } else {
                        d3d11_aware = false;
                    }
                } else {
                    d3d11_aware = false;
                }
            }

            let codec_api: Option<ICodecAPI> = mft.cast().ok();
            // Aplica ICodecAPI antes da negociação de tipos (alguns MFTs exigem pré-configuração).
            if let Some(ref api) = codec_api {
                apply_codec_api_settings(api, config);
            }

            // Configura tipo de saída H.264/AVC tentando perfis Main -> High -> Baseline.
            let mut output_configured = false;
            for profile in [
                AVENC_H264_PROFILE_MAIN,
                AVENC_H264_PROFILE_HIGH,
                AVENC_H264_PROFILE_BASE,
            ] {
                let out_type = build_h264_output_media_type(config, Some(profile))?;
                if unsafe { mft.SetOutputType(0, &out_type, 0) }.is_ok() {
                    output_configured = true;
                    break;
                }
            }
            if !output_configured {
                let fallback_out = build_h264_output_media_type(config, None)?;
                unsafe {
                    mft.SetOutputType(0, &fallback_out, 0).map_err(|e| {
                        CaptureError::MediaFoundationUnavailable(format!(
                            "SetOutputType H.264 falhou: {e}"
                        ))
                    })?;
                }
            }

            // Configura tipo de entrada NV12 (preferindo subtipo enumerado pelo próprio MFT).
            configure_nv12_input_type(&mft, config)?;

            // Reaplica ICodecAPI APÓS SetOutputType e SetInputType (NVENC/AMF/QSV frequentemente
            // resetam controle de taxa, GOP e B-frames durante a negociação de tipos de mídia).
            if let Some(ref api) = codec_api {
                apply_codec_api_settings(api, config);
            }

            let out_info = unsafe {
                mft.GetOutputStreamInfo(0).map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "GetOutputStreamInfo falhou: {e}"
                    ))
                })?
            };
            let mft_provides_output_samples = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES_FLAG
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES_FLAG))
                != 0;
            let output_buffer_size = out_info.cbSize;

            let event_gen: Option<IMFMediaEventGenerator> = if is_async {
                Some(mft.cast().map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "MFT assíncrono não implementa IMFMediaEventGenerator: {e}"
                    ))
                })?)
            } else {
                None
            };

            let (cached_sps, cached_pps) = unsafe { mft.GetOutputCurrentType(0) }
                .ok()
                .and_then(|mt| extract_sequence_header_from_media_type(&mt))
                .map(|(s, p)| (Some(s), Some(p)))
                .unwrap_or((None, None));

            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            }

            let info = H264EncoderInfo {
                name: name.to_string(),
                mode,
                is_async,
                d3d11_aware,
                width: config.width,
                height: config.height,
                fps: config.fps,
                bitrate_bps: config.bitrate_bps,
                gop_frames: config.gop_frames(),
            };

            Ok(CandidateBuildState {
                info,
                config: config.clone(),
                d3d_device: d3d_device.clone(),
                d3d_context: d3d_context.clone(),
                mft,
                event_gen,
                codec_api,
                dxgi_mgr,
                mft_provides_output_samples,
                output_buffer_size,
                cached_sps,
                cached_pps,
                _mf_scope: None,
            })
        }
    }

    impl Drop for MfH264Encoder {
        fn drop(&mut self) {
            if self.streaming_started {
                unsafe {
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                }
            }
            if let Ok(shutdown) = self.mft.cast::<IMFShutdown>() {
                unsafe {
                    let _ = shutdown.Shutdown();
                }
            }
        }
    }

    struct CandidateBuildState {
        info: H264EncoderInfo,
        config: H264EncoderConfig,
        d3d_device: ID3D11Device,
        d3d_context: ID3D11DeviceContext,
        mft: IMFTransform,
        event_gen: Option<IMFMediaEventGenerator>,
        codec_api: Option<ICodecAPI>,
        dxgi_mgr: Option<IMFDXGIDeviceManager>,
        mft_provides_output_samples: bool,
        output_buffer_size: u32,
        cached_sps: Option<Vec<u8>>,
        cached_pps: Option<Vec<u8>>,
        _mf_scope: Option<MfScope>,
    }

    impl CandidateBuildState {
        fn into_encoder(mut self) -> MfH264Encoder {
            let mf_scope = self
                ._mf_scope
                .take()
                .expect("MfScope sempre inicializado antes de construir MfH264Encoder");
            MfH264Encoder {
                info: self.info,
                config: self.config,
                d3d_device: self.d3d_device,
                d3d_context: self.d3d_context,
                mft: self.mft,
                event_gen: self.event_gen,
                codec_api: self.codec_api,
                _dxgi_mgr: self.dxgi_mgr,
                staging_nv12: None,
                mft_provides_output_samples: self.mft_provides_output_samples,
                output_buffer_size: self.output_buffer_size,
                pending_need_input: 0,
                cached_sps: self.cached_sps,
                cached_pps: self.cached_pps,
                streaming_started: true,
                _mf_scope: mf_scope,
            }
        }
    }

    enum PullOutputOutcome {
        GotSample,
        NeedMoreInput,
        StreamChange,
    }

    enum AsyncPollOutcome {
        EventProcessed,
        NoEvent,
        DrainComplete,
    }

    fn mf_pack_u32_pair(high: u32, low: u32) -> u64 {
        (u64::from(high) << 32) | u64::from(low)
    }

    fn mf_set_attribute_size(
        mt: &IMFMediaType,
        key: &GUID,
        width: u32,
        height: u32,
    ) -> Result<(), CaptureError> {
        unsafe {
            mt.SetUINT64(key, mf_pack_u32_pair(width, height))
                .map_err(|e| {
                    CaptureError::MediaFoundationUnavailable(format!(
                        "SetUINT64 (size/ratio) falhou: {e}"
                    ))
                })
        }
    }

    fn build_h264_output_media_type(
        config: &H264EncoderConfig,
        profile: Option<u32>,
    ) -> Result<IMFMediaType, CaptureError> {
        let out_type = unsafe {
            MFCreateMediaType().map_err(|e| {
                CaptureError::MediaFoundationUnavailable(format!("MFCreateMediaType falhou: {e}"))
            })?
        };
        unsafe {
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| CaptureError::MediaFoundationUnavailable(e.to_string()))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| CaptureError::MediaFoundationUnavailable(e.to_string()))?;
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps)
                .map_err(|e| CaptureError::MediaFoundationUnavailable(e.to_string()))?;
            out_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MF_VIDEO_INTERLACE_PROGRESSIVE)
                .map_err(|e| CaptureError::MediaFoundationUnavailable(e.to_string()))?;
        }
        mf_set_attribute_size(&out_type, &MF_MT_FRAME_SIZE, config.width, config.height)?;
        mf_set_attribute_size(&out_type, &MF_MT_FRAME_RATE, config.fps, 1)?;
        mf_set_attribute_size(&out_type, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;

        if let Some(p) = profile {
            unsafe {
                let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, p);
            }
        }
        Ok(out_type)
    }

    fn configure_nv12_input_type(
        mft: &IMFTransform,
        config: &H264EncoderConfig,
    ) -> Result<(), CaptureError> {
        let mut chosen: Option<IMFMediaType> = None;
        for idx in 0..32u32 {
            let Ok(cand) = (unsafe { mft.GetInputAvailableType(0, idx) }) else {
                break;
            };
            if let Ok(sub) = unsafe { cand.GetGUID(&MF_MT_SUBTYPE) } {
                if sub == MFVideoFormat_NV12 {
                    chosen = Some(cand);
                    break;
                }
            }
        }

        let in_type = match chosen {
            Some(mt) => mt,
            None => {
                let mt = unsafe {
                    MFCreateMediaType().map_err(|e| {
                        CaptureError::MediaFoundationUnavailable(format!(
                            "MFCreateMediaType (NV12) falhou: {e}"
                        ))
                    })?
                };
                unsafe {
                    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                        .map_err(|e| CaptureError::MediaFoundationUnavailable(e.to_string()))?;
                    mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                        .map_err(|e| CaptureError::MediaFoundationUnavailable(e.to_string()))?;
                }
                mt
            }
        };

        unsafe {
            let _ = in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MF_VIDEO_INTERLACE_PROGRESSIVE);
        }
        mf_set_attribute_size(&in_type, &MF_MT_FRAME_SIZE, config.width, config.height)?;
        mf_set_attribute_size(&in_type, &MF_MT_FRAME_RATE, config.fps, 1)?;
        mf_set_attribute_size(&in_type, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)?;

        unsafe {
            mft.SetInputType(0, &in_type, 0).map_err(|e| {
                CaptureError::MediaFoundationUnavailable(format!("SetInputType NV12 falhou: {e}"))
            })?;
        }
        Ok(())
    }

    fn apply_codec_api_settings(api: &ICodecAPI, config: &H264EncoderConfig) {
        let set_u32 = |guid: &GUID, val: u32| {
            let var = RawCodecVariant::from_u32(val);
            unsafe {
                let _ = api.SetValue(guid, cast_variant_ptr(&var));
            }
        };
        let set_bool = |guid: &GUID, val: bool| {
            let var = RawCodecVariant::from_bool(val);
            unsafe {
                let _ = api.SetValue(guid, cast_variant_ptr(&var));
            }
        };

        // Controle de taxa CBR + teto e buffer consistentes.
        set_u32(&CODECAPI_AVEncCommonRateControlMode, AVENC_RATE_CONTROL_CBR);
        set_u32(&CODECAPI_AVEncCommonMeanBitRate, config.bitrate_bps);
        set_u32(&CODECAPI_AVEncCommonMaxBitRate, config.bitrate_bps);
        // Buffer de ~1 segundo em bytes para estabilidade de taxa.
        set_u32(&CODECAPI_AVEncCommonBufferSize, (config.bitrate_bps / 8).max(65_536));

        // GOP fechado alinhado ao tamanho de segmento (~5 s) e B-pictures = 0 (DTS == PTS).
        set_u32(&CODECAPI_AVEncMPVGOPSize, config.gop_frames());
        set_u32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0);

        if config.low_latency {
            set_bool(&CODECAPI_AVEncCommonLowLatency, true);
            set_bool(&CODECAPI_AVLowLatencyMode, true);
        }
    }

    fn extract_sequence_header_from_media_type(
        mt: &IMFMediaType,
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        let size = unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()? } as usize;
        if size < 8 {
            return None;
        }
        let mut blob = vec![0u8; size];
        unsafe {
            mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None)
                .ok()?;
        }
        let (sps, pps) = extract_sps_pps_from_annex_b(&blob);
        match (sps, pps) {
            (Some(s), Some(p)) => Some((s, p)),
            _ => None,
        }
    }

    fn query_d3d_device_vendor_id(device: &ID3D11Device) -> u32 {
        let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() else {
            return 0;
        };
        let Ok(adapter) = (unsafe { dxgi_dev.GetAdapter() }) else {
            return 0;
        };
        unsafe { adapter.GetDesc().map(|d| d.VendorId).unwrap_or(0) }
    }

    fn enumerate_hw_h264_mfts() -> Vec<IMFActivate> {
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let first = enumerate_mfts(
            MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
            Some(&input_info),
            Some(&output_info),
        );
        if !first.is_empty() {
            return first;
        }
        enumerate_mfts(
            MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_ASYNCMFT.0),
            None,
            Some(&output_info),
        )
    }

    fn enumerate_sw_h264_mfts() -> Vec<IMFActivate> {
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        enumerate_mfts(
            MFT_ENUM_FLAG(
                MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
            ),
            Some(&input_info),
            Some(&output_info),
        )
    }

    fn enumerate_mfts(
        flags: MFT_ENUM_FLAG,
        input_type: Option<&MFT_REGISTER_TYPE_INFO>,
        output_type: Option<&MFT_REGISTER_TYPE_INFO>,
    ) -> Vec<IMFActivate> {
        let mut raw_array: *mut Option<IMFActivate> = null_mut();
        let mut count: u32 = 0;

        let res = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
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

    fn read_friendly_name(activate: &IMFActivate) -> Option<String> {
        let mut pwstr = PWSTR::null();
        let mut len: u32 = 0;
        unsafe {
            activate
                .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut len)
                .ok()?;
            let result = pwstr.to_string().ok();
            if !pwstr.0.is_null() {
                CoTaskMemFree(Some(pwstr.0 as *const c_void));
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_matching_identifies_major_gpu_vendors() {
        assert!(mft_matches_vendor("NVIDIA H.264 Encoder MFT", 0x10DE));
        assert!(mft_matches_vendor("AMDh264Encoder", 0x1002));
        assert!(mft_matches_vendor("Intel® Quick Sync Video H.264 Encoder MFT", 0x8086));
        assert!(!mft_matches_vendor("Microsoft H264 Video Encoder MFT", 0x10DE));
    }
}
