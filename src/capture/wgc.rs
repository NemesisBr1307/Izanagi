use crate::capture::health::DEFAULT_INITIAL_ZERO_FRAME_LIMIT;
#[cfg(not(windows))]
use crate::capture::types::CaptureError;
use crate::capture::types::{CapturePauseTrigger, CapturedFrameMeta};
#[cfg(not(windows))]
use crossbeam_channel::Receiver;

/// Configuração de captura exclusiva por janela via Windows Graphics Capture (WGC).
///
/// Sem fallback silencioso para monitor, GDI ou Desktop Duplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WgcCaptureConfig {
    pub hwnd: u64,
    pub ultrawide_16_9_crop: bool,
    pub max_output_width: u32,
    pub max_output_height: u32,
    pub cursor_capture: bool,
    pub frame_queue_capacity: usize,
    pub initial_zero_frame_limit: u32,
}

impl WgcCaptureConfig {
    pub fn for_window(hwnd: u64) -> Self {
        Self {
            hwnd,
            ultrawide_16_9_crop: true,
            max_output_width: 1920,
            max_output_height: 1080,
            cursor_capture: true,
            frame_queue_capacity: 4,
            initial_zero_frame_limit: DEFAULT_INITIAL_ZERO_FRAME_LIMIT,
        }
    }
}

/// Metadados iniciais retornados ao iniciar uma sessão WGC exclusiva por janela.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WgcStartInfo {
    pub hwnd: u64,
    pub initial_width: u32,
    pub initial_height: u32,
    /// `true` quando o Windows 10 (build < 20348) impõe a borda amarela obrigatória na janela capturada.
    pub yellow_border_active: bool,
}

/// Quadro NV12 entregue diretamente em memória de vídeo (GPU).
#[cfg(windows)]
#[derive(Clone)]
pub struct CapturedGpuFrame {
    pub meta: CapturedFrameMeta,
    pub nv12_texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
}

#[cfg(not(windows))]
#[derive(Debug, Clone)]
pub struct CapturedGpuFrame {
    pub meta: CapturedFrameMeta,
}

/// Eventos assíncronos emitidos pela sessão de captura WGC para o pipeline de vídeo/ator.
pub enum WgcCaptureEvent {
    Frame(CapturedGpuFrame),
    WindowUnavailable {
        diagnostic: &'static str,
        trigger: CapturePauseTrigger,
    },
    WindowClosed,
    PipelineError(String),
}

#[cfg(windows)]
mod win_wgc {
    use super::{CapturedGpuFrame, WgcCaptureConfig, WgcCaptureEvent, WgcStartInfo};
    use crate::capture::health::{
        InitialZeroFrameDetector, Win32WindowHealthProbe, WindowHealthProbe,
    };
    use crate::capture::processor::{
        D3D11ThumbnailScaler, D3D11VideoProcessorPipeline, ThumbnailGpuPollOutcome,
        ThumbnailSlotMeta,
    };
    use crate::capture::types::{CaptureError, CapturedFrameMeta, WINDOW_UNAVAILABLE_DIAGNOSTIC};
    use crossbeam_channel::{bounded, Receiver, TrySendError};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use windows::core::{IInspectable, Interface};
    use windows::Foundation::TypedEventHandler;
    use windows::Graphics::Capture::{
        Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Graphics::SizeInt32;
    use windows::Win32::Foundation::{HMODULE, HWND};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    struct SendDirect3DDevice(IDirect3DDevice);

    // SAFETY: CreateDirect3D11DeviceFromDXGIDevice cria o IDirect3DDevice a partir
    // de um ID3D11Device com SetMultithreadProtected(true). Após a transferência
    // para o callback, o acesso ocorre exclusivamente sob Mutex<FrameCallbackState>.
    unsafe impl Send for SendDirect3DDevice {}

    struct FrameCallbackState {
        pipeline: D3D11VideoProcessorPipeline,
        scaler: Option<D3D11ThumbnailScaler>,
        next_thumb: i64,
        winrt_device: SendDirect3DDevice,
        last_size: SizeInt32,
        frame_index: u64,
        zero_detector: InitialZeroFrameDetector,
        ultrawide_16_9_crop: bool,
        max_output_width: u32,
        max_output_height: u32,
    }

    /// Sessão ativa de captura exclusiva por janela (`CreateForWindow`) via WGC + D3D11 GPU pool.
    ///
    /// - Entrega texturas NV12 em memória de vídeo via `D3D11VideoProcessorPipeline`.
    /// - Nunca faz fallback silencioso para captura de monitor ou GDI.
    /// - Mantém contadores atômicos de `FrameArrived` para reconciliação de janela congelada.
    pub struct WgcWindowCapturer {
        start_info: WgcStartInfo,
        d3d_device: ID3D11Device,
        d3d_context: ID3D11DeviceContext,
        item: GraphicsCaptureItem,
        frame_pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        frame_arrived_token: Option<windows::Foundation::EventRegistrationToken>,
        closed_token: Option<windows::Foundation::EventRegistrationToken>,
        stopped: Arc<AtomicBool>,
        frames_arrived: Arc<AtomicU64>,
        frames_dropped_backpressure: Arc<AtomicU64>,
        events_rx: Receiver<WgcCaptureEvent>,
        thumbs: Receiver<ThumbnailGpuPollOutcome>,
    }

    impl WgcWindowCapturer {
        /// Inicia captura WGC exclusiva da janela `config.hwnd` via `CreateForWindow`.
        pub fn start(config: WgcCaptureConfig) -> Result<Self, CaptureError> {
            if config.hwnd == 0 {
                return Err(CaptureError::WgcUnavailable(
                    "HWND nulo; captura exclusiva por janela exige janela válida.".to_string(),
                ));
            }

            let native_hwnd = HWND(config.hwnd as *mut c_void);
            if !unsafe { IsWindow(native_hwnd).as_bool() } {
                return Err(CaptureError::WgcUnavailable(format!(
                    "HWND 0x{:X} não corresponde a uma janela Win32 válida.",
                    config.hwnd
                )));
            }

            // Pré-checagem imediata de afinidade de exibição (WDA_MONITOR / WDA_EXCLUDEFROMCAPTURE).
            let probe = Win32WindowHealthProbe;
            let health = probe.probe_window(config.hwnd);
            if health.display_affinity.is_capture_blocked() {
                return Err(CaptureError::ProtectedWindow(format!(
                    "afinidade de exibição {:?} bloqueia captura da janela",
                    health.display_affinity
                )));
            }

            if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
                return Err(CaptureError::WgcUnavailable(
                    "GraphicsCaptureSession::IsSupported retornou false.".to_string(),
                ));
            }

            let (d3d_device, d3d_context) = create_multithreaded_d3d11_device()?;
            let dxgi_device: IDXGIDevice = d3d_device.cast().map_err(|e| {
                CaptureError::WgcUnavailable(format!("falha ao obter IDXGIDevice: {e}"))
            })?;
            let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
                .map_err(|e| {
                    CaptureError::WgcUnavailable(format!(
                        "CreateDirect3D11DeviceFromDXGIDevice falhou: {e}"
                    ))
                })?;
            let winrt_device: IDirect3DDevice = inspectable.cast().map_err(|e| {
                CaptureError::WgcUnavailable(format!("cast para IDirect3DDevice falhou: {e}"))
            })?;

            // Captura ESTRITAMENTE por janela via IGraphicsCaptureItemInterop::CreateForWindow.
            let interop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(|e| {
                        CaptureError::WgcUnavailable(format!(
                            "falha ao obter IGraphicsCaptureItemInterop: {e}"
                        ))
                    })?;
            let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(native_hwnd) }
                .map_err(|e| {
                    CaptureError::WgcUnavailable(format!(
                        "CreateForWindow(0x{:X}) falhou (sem fallback para monitor): {e}",
                        config.hwnd
                    ))
                })?;

            let initial_size = item.Size().map_err(|e| {
                CaptureError::WgcUnavailable(format!("GraphicsCaptureItem::Size falhou: {e}"))
            })?;
            if initial_size.Width <= 0 || initial_size.Height <= 0 {
                return Err(CaptureError::WgcUnavailable(format!(
                    "janela reportou dimensões inválidas ({}x{})",
                    initial_size.Width, initial_size.Height
                )));
            }

            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                initial_size,
            )
            .map_err(|e| {
                CaptureError::WgcUnavailable(format!(
                    "Direct3D11CaptureFramePool::CreateFreeThreaded falhou: {e}"
                ))
            })?;

            let session = frame_pool.CreateCaptureSession(&item).map_err(|e| {
                CaptureError::WgcUnavailable(format!("CreateCaptureSession falhou: {e}"))
            })?;

            let _ = session.SetIsCursorCaptureEnabled(config.cursor_capture);
            // Em Windows 10 (< 20348), SetIsBorderRequired(false) falha com E_NOINTERFACE;
            // sinalizamos a borda amarela obrigatória no estado sem abortar a captura.
            let yellow_border_active = session.SetIsBorderRequired(false).is_err();

            let pipeline =
                D3D11VideoProcessorPipeline::new(d3d_device.clone(), d3d_context.clone()).map_err(
                    |e| {
                        CaptureError::VideoProcessorError(format!(
                            "falha ao criar D3D11VideoProcessorPipeline: {e}"
                        ))
                    },
                )?;

            let queue_cap = config.frame_queue_capacity.max(2);
            let (events_tx, events_rx) = bounded::<WgcCaptureEvent>(queue_cap);

            let stopped = Arc::new(AtomicBool::new(false));
            let frames_arrived = Arc::new(AtomicU64::new(0));
            let frames_dropped_backpressure = Arc::new(AtomicU64::new(0));

            let (thumb_tx, thumbs) = bounded(2);
            let scaler = D3D11ThumbnailScaler::new(d3d_device.clone(), d3d_context.clone()).ok();
            let callback_state = Arc::new(Mutex::new(FrameCallbackState {
                pipeline,
                scaler,
                next_thumb: 0,
                winrt_device: SendDirect3DDevice(winrt_device),
                last_size: initial_size,
                frame_index: 0,
                zero_detector: InitialZeroFrameDetector::new(config.initial_zero_frame_limit),
                ultrawide_16_9_crop: config.ultrawide_16_9_crop,
                max_output_width: config.max_output_width,
                max_output_height: config.max_output_height,
            }));

            let closed_stopped = Arc::clone(&stopped);
            let closed_tx = events_tx.clone();
            let closed_token = item
                .Closed(
                    &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
                        move |_sender, _args| {
                            if !closed_stopped.swap(true, Ordering::SeqCst) {
                                let _ = closed_tx.try_send(WgcCaptureEvent::WindowClosed);
                            }
                            Ok(())
                        },
                    ),
                )
                .map_err(|e| {
                    CaptureError::WgcUnavailable(format!(
                        "falha ao registrar GraphicsCaptureItem::Closed: {e}"
                    ))
                })?;

            let fa_stopped = Arc::clone(&stopped);
            let fa_frames = Arc::clone(&frames_arrived);
            let fa_dropped = Arc::clone(&frames_dropped_backpressure);
            let fa_state = Arc::clone(&callback_state);
            let fa_tx = events_tx;

            let frame_arrived_token = frame_pool
                .FrameArrived(
                    &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
                        move |sender, _args| {
                            if fa_stopped.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            let Some(pool) = sender.as_ref() else {
                                return Ok(());
                            };
                            let frame = match pool.TryGetNextFrame() {
                                Ok(f) => f,
                                Err(_) => return Ok(()),
                            };

                            fa_frames.fetch_add(1, Ordering::Relaxed);

                            let content_size = match frame.ContentSize() {
                                Ok(s) => s,
                                Err(_) => {
                                    let _ = frame.Close();
                                    return Ok(());
                                }
                            };
                            let rel_time_100ns = frame
                                .SystemRelativeTime()
                                .map(|ts| ts.Duration)
                                .unwrap_or(0);

                            let surface = match frame.Surface() {
                                Ok(s) => s,
                                Err(err) => {
                                    let _ = frame.Close();
                                    let _ = fa_tx.try_send(WgcCaptureEvent::PipelineError(
                                        format!("Surface() falhou: {err}"),
                                    ));
                                    return Ok(());
                                }
                            };

                            let dxgi_access: IDirect3DDxgiInterfaceAccess = match surface.cast() {
                                Ok(a) => a,
                                Err(err) => {
                                    let _ = frame.Close();
                                    let _ = fa_tx.try_send(WgcCaptureEvent::PipelineError(
                                        format!("IDirect3DDxgiInterfaceAccess falhou: {err}"),
                                    ));
                                    return Ok(());
                                }
                            };

                            let bgra_texture: ID3D11Texture2D =
                                match unsafe { dxgi_access.GetInterface() } {
                                    Ok(t) => t,
                                    Err(err) => {
                                        let _ = frame.Close();
                                        let _ = fa_tx.try_send(WgcCaptureEvent::PipelineError(
                                            format!("GetInterface<ID3D11Texture2D> falhou: {err}"),
                                        ));
                                        return Ok(());
                                    }
                                };

                            if let Ok(mut guard) = fa_state.lock() {
                                let mut resized_since_prev = false;
                                if content_size.Width > 0
                                    && content_size.Height > 0
                                    && (content_size.Width != guard.last_size.Width
                                        || content_size.Height != guard.last_size.Height)
                                {
                                    // Redimensionamento dinâmico do pool WGC sem interromper a sessão.
                                    let _ = pool.Recreate(
                                        &guard.winrt_device.0,
                                        DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                        2,
                                        content_size,
                                    );
                                    guard.last_size = content_size;
                                    resized_since_prev = true;
                                }

                                let content_w = content_size.Width.max(0) as u32;
                                let content_h = content_size.Height.max(0) as u32;

                                // Amostragem esparsa somente nos quadros iniciais para detectar
                                // bloqueio silencioso (anti-cheat retornando 100% zeros sem erro).
                                if guard.zero_detector.should_sample() {
                                    if let Ok(all_zero) =
                                        guard.pipeline.sample_bgra_texture_is_all_zero(
                                            &bgra_texture,
                                            content_w,
                                            content_h,
                                        )
                                    {
                                        if let Some(trigger) =
                                            guard.zero_detector.observe_sample(all_zero)
                                        {
                                            let _ = fa_tx.try_send(
                                                WgcCaptureEvent::WindowUnavailable {
                                                    diagnostic: WINDOW_UNAVAILABLE_DIAGNOSTIC,
                                                    trigger,
                                                },
                                            );
                                            let _ = frame.Close();
                                            return Ok(());
                                        }
                                    }
                                }

                                let ultrawide = guard.ultrawide_16_9_crop;
                                let max_w = guard.max_output_width;
                                let max_h = guard.max_output_height;

                                // O callback possui o contexto imediato. Nunca espera pelo Map nem pelo JPEG.
                                let due = rel_time_100ns >= guard.next_thumb;
                                if let Some(scaler) = guard.scaler.as_mut() {
                                    if let Ok(ready @ ThumbnailGpuPollOutcome::Ready { .. }) =
                                        scaler.poll_ready_bgra_nonblocking()
                                    {
                                        let _ = thumb_tx.try_send(ready);
                                    }
                                    if due {
                                        let meta = ThumbnailSlotMeta {
                                            session_id: 0,
                                            segment_id: None,
                                            seq: 0,
                                            generation: 0,
                                            timestamp_ms: (rel_time_100ns.max(0) / 10000) as u64,
                                        };
                                        if let Err(err) = scaler.submit_downscale_to_staging(
                                            &bgra_texture,
                                            content_w,
                                            content_h,
                                            ultrawide,
                                            meta,
                                        ) {
                                            crate::logging::log(format!(
                                                "Aviso: falha ao submeter miniatura GPU (t={} ms): {err}",
                                                meta.timestamp_ms
                                            ));
                                        }
                                        guard.next_thumb =
                                            rel_time_100ns.saturating_add(20_000_000);
                                    }
                                }
                                match guard.pipeline.convert_bgra_to_nv12(
                                    &bgra_texture,
                                    content_w,
                                    content_h,
                                    ultrawide,
                                    max_w,
                                    max_h,
                                ) {
                                    Ok(Some(converted)) => {
                                        let frame_idx = guard.frame_index;
                                        guard.frame_index = guard.frame_index.saturating_add(1);
                                        let meta = CapturedFrameMeta {
                                            frame_index: frame_idx,
                                            system_relative_time_100ns: rel_time_100ns,
                                            source_texture_width: converted
                                                .plan
                                                .source_texture_width,
                                            source_texture_height: converted
                                                .plan
                                                .source_texture_height,
                                            content_width: converted.plan.effective_content_width,
                                            content_height: converted.plan.effective_content_height,
                                            crop_rect: converted.plan.src_crop,
                                            output_width: converted.plan.output_width,
                                            output_height: converted.plan.output_height,
                                            resized_since_prev,
                                        };
                                        let gpu_frame = CapturedGpuFrame {
                                            meta,
                                            nv12_texture: converted.nv12_texture,
                                        };
                                        if let Err(TrySendError::Full(_)) =
                                            fa_tx.try_send(WgcCaptureEvent::Frame(gpu_frame))
                                        {
                                            fa_dropped.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                    Ok(None) => {
                                        // Janela minimizada ou < 2 px durante transição: ignora quadro.
                                    }
                                    Err(err) => {
                                        let _ = fa_tx.try_send(WgcCaptureEvent::PipelineError(
                                            format!("VideoProcessorBlt falhou: {err}"),
                                        ));
                                    }
                                }
                            }

                            let _ = frame.Close();
                            Ok(())
                        },
                    ),
                )
                .map_err(|e| {
                    let _ = item.RemoveClosed(closed_token);
                    CaptureError::WgcUnavailable(format!(
                        "falha ao registrar FrameArrived no pool WGC: {e}"
                    ))
                })?;

            if let Err(e) = session.StartCapture() {
                let _ = frame_pool.RemoveFrameArrived(frame_arrived_token);
                let _ = item.RemoveClosed(closed_token);
                let _ = session.Close();
                let _ = frame_pool.Close();
                return Err(CaptureError::WgcUnavailable(format!(
                    "GraphicsCaptureSession::StartCapture falhou: {e}"
                )));
            }

            Ok(Self {
                start_info: WgcStartInfo {
                    hwnd: config.hwnd,
                    initial_width: initial_size.Width as u32,
                    initial_height: initial_size.Height as u32,
                    yellow_border_active,
                },
                d3d_device,
                d3d_context,
                item,
                frame_pool,
                session,
                frame_arrived_token: Some(frame_arrived_token),
                closed_token: Some(closed_token),
                stopped,
                frames_arrived,
                frames_dropped_backpressure,
                events_rx,
                thumbs,
            })
        }

        pub fn start_info(&self) -> WgcStartInfo {
            self.start_info
        }

        pub fn d3d_device(&self) -> &ID3D11Device {
            &self.d3d_device
        }

        pub fn d3d_context(&self) -> &ID3D11DeviceContext {
            &self.d3d_context
        }

        pub fn thumbnails(&self) -> &Receiver<ThumbnailGpuPollOutcome> {
            &self.thumbs
        }

        pub fn events(&self) -> &Receiver<WgcCaptureEvent> {
            &self.events_rx
        }

        pub fn frames_arrived_count(&self) -> u64 {
            self.frames_arrived.load(Ordering::Relaxed)
        }

        pub fn frames_dropped_backpressure(&self) -> u64 {
            self.frames_dropped_backpressure.load(Ordering::Relaxed)
        }

        pub fn stop(&mut self) {
            self.stopped.store(true, Ordering::SeqCst);
            if let Some(token) = self.frame_arrived_token.take() {
                let _ = self.frame_pool.RemoveFrameArrived(token);
            }
            if let Some(token) = self.closed_token.take() {
                let _ = self.item.RemoveClosed(token);
            }
            let _ = self.session.Close();
            let _ = self.frame_pool.Close();
        }
    }

    impl Drop for WgcWindowCapturer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn create_multithreaded_d3d11_device(
    ) -> Result<(ID3D11Device, ID3D11DeviceContext), CaptureError> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

        unsafe {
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
        }
        .map_err(|e| {
            CaptureError::WgcUnavailable(format!("D3D11CreateDevice (hardware) falhou: {e}"))
        })?;

        let (Some(device), Some(context)) = (device, context) else {
            return Err(CaptureError::WgcUnavailable(
                "D3D11CreateDevice não retornou dispositivo/contexto.".to_string(),
            ));
        };

        let mt = context.cast::<ID3D11Multithread>().map_err(|e| {
            CaptureError::WgcUnavailable(format!("falha ao obter ID3D11Multithread: {e}"))
        })?;
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }

        Ok((device, context))
    }
}

#[cfg(windows)]
pub use win_wgc::WgcWindowCapturer;

#[cfg(not(windows))]
pub struct WgcWindowCapturer {
    start_info: WgcStartInfo,
    events_rx: Receiver<WgcCaptureEvent>,
}

#[cfg(not(windows))]
impl WgcWindowCapturer {
    pub fn start(_config: WgcCaptureConfig) -> Result<Self, CaptureError> {
        Err(CaptureError::UnsupportedPlatform)
    }

    pub fn start_info(&self) -> WgcStartInfo {
        self.start_info
    }

    pub fn events(&self) -> &Receiver<WgcCaptureEvent> {
        &self.events_rx
    }

    pub fn frames_arrived_count(&self) -> u64 {
        0
    }

    pub fn frames_dropped_backpressure(&self) -> u64 {
        0
    }

    pub fn stop(&mut self) {}
}
