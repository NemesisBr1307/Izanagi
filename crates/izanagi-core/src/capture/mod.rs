pub mod encoder;
pub mod health;
pub mod processor;
pub mod types;
pub mod wgc;

pub use encoder::{
    mft_matches_vendor, select_h264_encoder_candidates, EncodedH264Packet, EncoderCandidate,
    H264EncoderConfig, H264EncoderInfo, MfH264Encoder, DEFAULT_H264_BITRATE_BPS,
    DEFAULT_SEGMENT_DURATION_SECS, MAX_H264_BITRATE_BPS, MIN_H264_BITRATE_BPS,
};
pub use health::{
    compute_sparse_sample_points, is_bgra_sample_all_zero, CaptureHealthAction,
    CaptureHealthMonitor, InitialZeroFrameDetector, Win32WindowHealthProbe, WindowHealthProbe,
    WindowHealthSnapshot, DEFAULT_HUNG_TOLERANCE_MS, DEFAULT_INITIAL_ZERO_FRAME_LIMIT,
    MAX_HUNG_TOLERANCE_MS, MIN_HUNG_TOLERANCE_MS,
};
pub use processor::{
    compute_nv12_output_dimensions, copy_bgra_rows_with_pitch, plan_gpu_bgra_to_nv12,
    plan_gpu_thumbnail_320x180, GpuConvertPlan, ThumbnailDownscalePlan, ThumbnailGpuPollOutcome,
    ThumbnailGpuSubmitOutcome, ThumbnailSlotMeta, THUMBNAIL_HEIGHT, THUMBNAIL_STAGING_SLOT_COUNT,
    THUMBNAIL_WIDTH,
};
#[cfg(windows)]
pub use processor::{ConvertedNv12Frame, D3D11ThumbnailScaler, D3D11VideoProcessorPipeline};
pub use types::{
    compute_ultrawide_16_9_crop, is_wgc_yellow_border_mandatory, vendor_name, Capabilities,
    CapabilityProbeStatus, CaptureError, CapturePauseTrigger, CaptureSource, CaptureSourceKind,
    CapturedFrameMeta, CropRect, EncoderMode, GpuAdapterInfo, GpuLuid, VideoEncoderInfo,
    WindowDisplayAffinityKind, WDA_EXCLUDEFROMCAPTURE_RAW, WDA_MONITOR_RAW, WDA_NONE_RAW,
    WINDOWS_10_YELLOW_BORDER_MIN_BUILD, WINDOW_UNAVAILABLE_DIAGNOSTIC,
};
pub use wgc::{
    CapturedGpuFrame, WgcCaptureConfig, WgcCaptureEvent, WgcStartInfo, WgcWindowCapturer,
};

/// Sonda capacidades reais do sistema sem abortar quando módulos estiverem indisponíveis.
pub fn probe_capabilities() -> Capabilities {
    #[cfg(windows)]
    {
        win_probe::probe_capabilities_windows()
    }

    #[cfg(not(windows))]
    {
        let reason = CaptureError::UnsupportedPlatform.to_string();
        Capabilities {
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            windows_build_number: None,
            wgc_window_capture: CapabilityProbeStatus::Unavailable {
                reason: reason.clone(),
            },
            wgc_yellow_border_mandatory: false,
            d3d11_video_processor: CapabilityProbeStatus::Unavailable {
                reason: reason.clone(),
            },
            media_foundation: CapabilityProbeStatus::Unavailable {
                reason: reason.clone(),
            },
            h264_hardware_encoders: Vec::new(),
            h264_software_available: false,
            aac_encoder_available: false,
            aac_four_instances_verified: false,
            process_audio_loopback: CapabilityProbeStatus::Unavailable {
                reason: reason.clone(),
            },
            gpu_adapters: Vec::new(),
            notes: vec![reason],
        }
    }
}

/// Garante em tempo de compilação que todos os bindings Win32/WinRT/MF/WASAPI das seções 6.2 e 6.3
/// resolvem sem `build.rs` próprio. Retorna a contagem de símbolos verificados.
pub fn verify_win32_mf_bindings_compile() -> usize {
    #[cfg(windows)]
    {
        win_probe::verify_bindings_compile()
    }

    #[cfg(not(windows))]
    {
        0
    }
}

#[cfg(windows)]
mod win_probe {
    use super::types::{
        is_wgc_yellow_border_mandatory, vendor_name, Capabilities, CapabilityProbeStatus,
        EncoderMode, GpuAdapterInfo, GpuLuid, VideoEncoderInfo,
    };
    use crossbeam_channel::bounded;
    use std::ffi::c_void;
    use std::mem::{align_of, size_of};
    use std::ptr::null_mut;
    use std::time::Duration;
    use windows::core::{implement, IUnknown, Interface, GUID, HRESULT, PWSTR};
    use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureSession};
    use windows::Win32::Foundation::{HMODULE, RPC_E_CHANGED_MODE};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11VideoContext,
        ID3D11VideoDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
        DXGI_ERROR_NOT_FOUND,
    };
    use windows::Win32::Media::Audio::{
        ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
        IAudioCaptureClient, IAudioClient, AUDIOCLIENT_ACTIVATION_PARAMS,
        AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    };
    use windows::Win32::Media::MediaFoundation::{
        CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
        CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
        CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFSample,
        IMFTransform, MFAudioFormat_AAC, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
        MFMediaType_Audio, MFMediaType_Video, MFShutdown, MFStartup, MFTEnumEx,
        MFT_FRIENDLY_NAME_Attribute, MFVideoFormat_H264, MFVideoFormat_NV12, MFSTARTUP_NOSOCKET,
        MFT_CATEGORY_AUDIO_ENCODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    };
    use windows::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject, IAgileObject_Impl, BLOB,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

    struct ComScope {
        should_uninit: bool,
    }

    impl ComScope {
        fn enter_mta() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // RPC_E_CHANGED_MODE indica thread já inicializada (ex.: STA); não chamar CoUninitialize.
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
        fn startup() -> windows::core::Result<Self> {
            unsafe {
                MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)?;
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

    /// Layout ABI idêntico ao `PROPVARIANT` (`VT_BLOB`) sem executar `PropVariantClear`
    /// sobre memória alocada na stack.
    #[repr(C)]
    struct RawBlobPropVariant {
        vt: u16,
        w_reserved1: u16,
        w_reserved2: u16,
        w_reserved3: u16,
        blob: BLOB,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = {
        assert!(size_of::<RawBlobPropVariant>() == 24);
        assert!(align_of::<RawBlobPropVariant>() == 8);
    };

    #[inline]
    fn cast_propvariant_ptr<T>(raw: &RawBlobPropVariant) -> *const T {
        assert_eq!(
            size_of::<RawBlobPropVariant>(),
            size_of::<T>(),
            "tamanho ABI de RawBlobPropVariant deve coincidir com PROPVARIANT"
        );
        assert_eq!(
            align_of::<RawBlobPropVariant>(),
            align_of::<T>(),
            "alinhamento ABI de RawBlobPropVariant deve coincidir com PROPVARIANT"
        );
        (raw as *const RawBlobPropVariant).cast::<T>()
    }

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct LoopbackProbeHandler {
        tx: crossbeam_channel::Sender<HRESULT>,
    }

    impl IAgileObject_Impl for LoopbackProbeHandler_Impl {}

    impl IActivateAudioInterfaceCompletionHandler_Impl for LoopbackProbeHandler_Impl {
        fn ActivateCompleted(
            &self,
            operation: Option<&IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let mut activate_hr = HRESULT(-1);
            let mut activated: Option<IUnknown> = None;
            if let Some(op) = operation {
                unsafe {
                    let _ = op.GetActivateResult(&mut activate_hr, &mut activated);
                }
            }
            let _ = self.tx.try_send(activate_hr);
            Ok(())
        }
    }

    pub fn verify_bindings_compile() -> usize {
        // Referências sem efeitos colaterais para comprovar a resolução de tipos, GUIDs e funções
        // exigidos nas seções 6.2, 6.3 e 12.3 sem qualquer build.rs autoral.
        let guids: [GUID; 11] = [
            CODECAPI_AVEncMPVGOPSize,
            CODECAPI_AVEncMPVDefaultBPictureCount,
            CODECAPI_AVEncCommonMeanBitRate,
            CODECAPI_AVEncCommonRateControlMode,
            CODECAPI_AVEncVideoForceKeyFrame,
            MF_TRANSFORM_ASYNC_UNLOCK,
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_CATEGORY_AUDIO_ENCODER,
            MFVideoFormat_NV12,
            MFVideoFormat_H264,
            MFAudioFormat_AAC,
        ];

        let interface_iids: [GUID; 10] = [
            ICodecAPI::IID,
            IMFDXGIDeviceManager::IID,
            IMFTransform::IID,
            IMFSample::IID,
            ID3D11VideoDevice::IID,
            ID3D11VideoContext::IID,
            IGraphicsCaptureItemInterop::IID,
            IAudioClient::IID,
            IAudioCaptureClient::IID,
            IActivateAudioInterfaceCompletionHandler::IID,
        ];

        let _fn_ptrs = (
            MFCreateDXGIDeviceManager as *const (),
            MFTEnumEx as *const (),
            BCRYPT_USE_SYSTEM_PREFERRED_RNG.0,
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK.0 as usize,
            size_of::<AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS>(),
            size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>(),
            size_of::<Direct3D11CaptureFramePool>(),
        );

        // Closure não executada para comprovar resolução de funções com parâmetros genéricos `Param`.
        let _verify_generic_bindings = || unsafe {
            let _ = MFCreateDXGISurfaceBuffer(&GUID::zeroed(), None::<&IUnknown>, 0, false);
            let _ = D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                None,
                None,
                None,
            );
            let mut tmp = [0u8; 1];
            let _ = BCryptGenRandom(None, &mut tmp, BCRYPT_USE_SYSTEM_PREFERRED_RNG);
        };

        let _ = (_fn_ptrs, _verify_generic_bindings);
        guids.len() + interface_iids.len()
    }

    #[repr(C)]
    struct RtlOsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(lp_version_information: *mut RtlOsVersionInfoW) -> i32;
    }

    fn detect_windows_os_version() -> Option<(u32, u32)> {
        let mut info = RtlOsVersionInfoW {
            dw_os_version_info_size: size_of::<RtlOsVersionInfoW>() as u32,
            dw_major_version: 0,
            dw_minor_version: 0,
            dw_build_number: 0,
            dw_platform_id: 0,
            sz_csd_version: [0u16; 128],
        };
        let status = unsafe { RtlGetVersion(&mut info) };
        if status == 0 && info.dw_build_number > 0 {
            Some((info.dw_major_version, info.dw_build_number))
        } else {
            None
        }
    }

    pub fn probe_capabilities_windows() -> Capabilities {
        let _com = ComScope::enter_mta();
        let mut notes = Vec::new();

        let os_version = detect_windows_os_version();
        let windows_build_number = os_version.map(|(_, build)| build);
        let wgc_yellow_border_mandatory = os_version
            .map(|(major, build)| is_wgc_yellow_border_mandatory(major, build))
            .unwrap_or(false);

        if wgc_yellow_border_mandatory {
            notes.push(format!(
                "Windows 10 (build {}) detectado: o WGC impõe borda amarela obrigatória na janela capturada.",
                windows_build_number.unwrap_or(0)
            ));
        }

        let wgc_window_capture = probe_wgc();
        let gpu_adapters = probe_dxgi_adapters(&mut notes);
        let d3d11_video_processor = probe_d3d11_video_processor();

        let mut h264_hardware_encoders = Vec::new();
        let mut h264_software_available = false;
        let mut aac_encoder_available = false;
        let mut aac_four_instances_verified = false;

        let media_foundation = match MfScope::startup() {
            Ok(_mf) => {
                h264_hardware_encoders = enumerate_h264_encoders(
                    MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0),
                    EncoderMode::Hardware,
                );
                let sw_encoders = enumerate_h264_encoders(
                    MFT_ENUM_FLAG(
                        MFT_ENUM_FLAG_SYNCMFT.0
                            | MFT_ENUM_FLAG_ASYNCMFT.0
                            | MFT_ENUM_FLAG_SORTANDFILTER.0,
                    ),
                    EncoderMode::Software,
                );
                h264_software_available = !sw_encoders.is_empty();

                let (aac_found, aac_four_ok) = probe_aac_encoders();
                aac_encoder_available = aac_found;
                aac_four_instances_verified = aac_four_ok;

                if h264_hardware_encoders.is_empty() {
                    notes.push(
                        "Nenhum MFT H.264 de hardware detectado; perfil reduzido por software exige escolha explícita."
                            .to_string(),
                    );
                }
                if !aac_four_instances_verified {
                    notes.push(
                        "Não foi possível confirmar 4 ativações simultâneas do encoder AAC; exportação dupla indisponível."
                            .to_string(),
                    );
                }

                CapabilityProbeStatus::Available
            }
            Err(err) => {
                let reason = format!(
                    "MFStartup falhou ({err}); em edições Windows N instale o Media Feature Pack."
                );
                notes.push(reason.clone());
                CapabilityProbeStatus::Unavailable { reason }
            }
        };

        let process_audio_loopback = probe_process_loopback();
        if let CapabilityProbeStatus::Reduced { ref reason }
        | CapabilityProbeStatus::Unavailable { ref reason } = process_audio_loopback
        {
            notes.push(reason.clone());
        }

        Capabilities {
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            windows_build_number,
            wgc_window_capture,
            wgc_yellow_border_mandatory,
            d3d11_video_processor,
            media_foundation,
            h264_hardware_encoders,
            h264_software_available,
            aac_encoder_available,
            aac_four_instances_verified,
            process_audio_loopback,
            gpu_adapters,
            notes,
        }
    }

    fn probe_wgc() -> CapabilityProbeStatus {
        // A fábrica não pode sobreviver à desmontagem do apartamento entre sondagens.
        match windows::core::factory::<
            GraphicsCaptureSession,
            windows::Graphics::Capture::IGraphicsCaptureSessionStatics,
        >()
        .and_then(|factory| unsafe {
            let mut supported = false;
            (factory.vtable().IsSupported)(factory.as_raw(), &mut supported).map(|| supported)
        }) {
            Ok(true) => CapabilityProbeStatus::Available,
            Ok(false) => CapabilityProbeStatus::Unavailable {
                reason: "GraphicsCaptureSession::IsSupported retornou false.".to_string(),
            },
            Err(err) => CapabilityProbeStatus::Unavailable {
                reason: format!("Falha ao consultar GraphicsCaptureSession::IsSupported: {err}"),
            },
        }
    }

    fn probe_dxgi_adapters(notes: &mut Vec<String>) -> Vec<GpuAdapterInfo> {
        let mut adapters = Vec::new();
        let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
            Ok(f) => f,
            Err(err) => {
                notes.push(format!("CreateDXGIFactory1 falhou: {err}"));
                return adapters;
            }
        };

        let mut index = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(index) } {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(err) => {
                    notes.push(format!("EnumAdapters1({index}) falhou: {err}"));
                    break;
                }
            };

            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                let end = desc
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..end]);
                let is_software = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;

                adapters.push(GpuAdapterInfo {
                    index,
                    name,
                    vendor_id: desc.VendorId,
                    vendor_name: vendor_name(desc.VendorId).to_string(),
                    device_id: desc.DeviceId,
                    luid: GpuLuid {
                        low_part: desc.AdapterLuid.LowPart,
                        high_part: desc.AdapterLuid.HighPart,
                    },
                    dedicated_video_memory_bytes: desc.DedicatedVideoMemory as u64,
                    is_software,
                });
            }

            index = index.saturating_add(1);
        }

        adapters
    }

    fn probe_d3d11_video_processor() -> CapabilityProbeStatus {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

        let create_res = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };

        if let Err(err) = create_res {
            return CapabilityProbeStatus::Unavailable {
                reason: format!("D3D11CreateDevice (hardware) falhou: {err}"),
            };
        }

        let (Some(dev), Some(ctx)) = (device, context) else {
            return CapabilityProbeStatus::Unavailable {
                reason: "D3D11CreateDevice não retornou dispositivo/contexto.".to_string(),
            };
        };

        let video_dev: windows::core::Result<ID3D11VideoDevice> = dev.cast();
        let video_ctx: windows::core::Result<ID3D11VideoContext> = ctx.cast();
        match (video_dev, video_ctx) {
            (Ok(_), Ok(_)) => CapabilityProbeStatus::Available,
            (Err(e), _) | (_, Err(e)) => CapabilityProbeStatus::Unavailable {
                reason: format!("Interfaces D3D11 Video Processor indisponíveis: {e}"),
            },
        }
    }

    fn enumerate_h264_encoders(flags: MFT_ENUM_FLAG, mode: EncoderMode) -> Vec<VideoEncoderInfo> {
        let input_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut list = Vec::new();
        let activates = enumerate_mfts(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input_type),
            Some(&output_type),
        );

        for activate in activates {
            let name = read_friendly_name(&activate).unwrap_or_else(|| "H.264 MFT".to_string());
            list.push(VideoEncoderInfo {
                name,
                mode,
                codec: "avc1".to_string(),
            });
        }

        list
    }

    fn probe_aac_encoders() -> (bool, bool) {
        let output_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        let flags = MFT_ENUM_FLAG(
            MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
        );

        let activates = enumerate_mfts(MFT_CATEGORY_AUDIO_ENCODER, flags, None, Some(&output_type));
        let Some(first) = activates.first() else {
            return (false, false);
        };

        // Prova de 4 instâncias independentes de IMFTransform (seção 6.3 e 12.3).
        let mut instances: Vec<IMFTransform> = Vec::with_capacity(4);
        for _ in 0..4 {
            match unsafe { first.ActivateObject::<IMFTransform>() } {
                Ok(mft) => instances.push(mft),
                Err(_) => break,
            }
        }

        let four_ok = instances.len() == 4;
        drop(instances);
        (true, four_ok)
    }

    fn enumerate_mfts(
        category: GUID,
        flags: MFT_ENUM_FLAG,
        input_type: Option<&MFT_REGISTER_TYPE_INFO>,
        output_type: Option<&MFT_REGISTER_TYPE_INFO>,
    ) -> Vec<IMFActivate> {
        let mut raw_array: *mut Option<IMFActivate> = null_mut();
        let mut count: u32 = 0;

        let res = unsafe {
            MFTEnumEx(
                category,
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

    fn probe_process_loopback() -> CapabilityProbeStatus {
        let pid = unsafe { GetCurrentProcessId() };
        let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };

        let raw_prop = RawBlobPropVariant {
            vt: VT_BLOB.0,
            w_reserved1: 0,
            w_reserved2: 0,
            w_reserved3: 0,
            blob: BLOB {
                cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
            },
        };

        let (tx, rx) = bounded::<HRESULT>(1);
        let handler: IActivateAudioInterfaceCompletionHandler = LoopbackProbeHandler { tx }.into();

        let op_result = unsafe {
            ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(cast_propvariant_ptr(&raw_prop)),
                &handler,
            )
        };

        let _operation = match op_result {
            Ok(op) => op,
            Err(err) => {
                return CapabilityProbeStatus::Reduced {
                    reason: format!(
                        "Application Loopback por PID indisponível (requer Windows build >= 20348): {err}. Modo reduzido: vídeo + microfone."
                    ),
                };
            }
        };

        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(hr) if hr.is_ok() => CapabilityProbeStatus::Available,
            Ok(hr) => CapabilityProbeStatus::Reduced {
                reason: format!(
                    "Ativação Application Loopback por PID retornou HRESULT 0x{:08X} (requer build >= 20348). Modo reduzido: vídeo + microfone.",
                    hr.0 as u32
                ),
            },
            Err(_) => CapabilityProbeStatus::Reduced {
                reason: "Timeout ao validar ativação Application Loopback por PID. Modo reduzido: vídeo + microfone."
                    .to_string(),
            },
        }
    }
}
