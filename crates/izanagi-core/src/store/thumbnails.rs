use crate::capture::{
    ThumbnailSlotMeta, THUMBNAIL_HEIGHT, THUMBNAIL_STAGING_SLOT_COUNT, THUMBNAIL_WIDTH,
};
use crate::store::index::{NewThumbnailParams, StoreError, StoreIndex, ThumbnailRecord};
use crate::store::writer::{
    remove_file_with_retry, write_thumbnail_atomic_unsynced, ManagedBufferRoot, ThumbnailPayload,
};
use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Capacidade padrão da fila limitada de codificação JPEG fora do caminho crítico (seção 2.1).
pub const DEFAULT_THUMBNAIL_QUEUE_CAPACITY: usize = 2;
/// Qualidade padrão de compressão JPEG (0.0..=1.0) para miniaturas 320×180.
pub const DEFAULT_THUMBNAIL_JPEG_QUALITY: f32 = 0.78;
/// Intervalo padrão de amostragem de miniatura por segmento (~5 s conforme B9 / 2 s configurável).
pub const DEFAULT_SEGMENT_THUMBNAIL_INTERVAL_MS: u64 = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThumbnailError {
    InvalidDimensions { width: u32, height: u32 },
    InvalidBufferLen { expected: usize, actual: usize },
    UnsupportedPlatform,
    Wic(String),
    Codec(String),
    Store(StoreError),
}

impl std::fmt::Display for ThumbnailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => {
                write!(f, "dimensões de miniatura inválidas: {width}x{height}")
            }
            Self::InvalidBufferLen { expected, actual } => write!(
                f,
                "tamanho do buffer BGRA incompatível (esperado {expected} bytes, obtido {actual})"
            ),
            Self::UnsupportedPlatform => {
                write!(f, "codificação JPEG via WIC requer plataforma Windows")
            }
            Self::Wic(m) => write!(f, "erro WIC ao codificar miniatura JPEG: {m}"),
            Self::Codec(m) => write!(f, "erro de codec JPEG na miniatura: {m}"),
            Self::Store(e) => write!(f, "erro de armazenamento na miniatura: {e}"),
        }
    }
}

impl std::error::Error for ThumbnailError {}

impl From<StoreError> for ThumbnailError {
    fn from(value: StoreError) -> Self {
        Self::Store(value)
    }
}

/// Abstração testável do codificador JPEG de miniaturas (WIC nativo no Windows; `image` em testes determinísticos).
pub trait ThumbnailJpegEncoder: Send + Sync {
    fn encode_bgra(
        &self,
        bgra: &[u8],
        width: u32,
        height: u32,
        quality: f32,
    ) -> Result<Vec<u8>, ThumbnailError>;
}

/// Codificador JPEG nativo do Windows via WIC (`Win32_Graphics_Imaging`).
#[derive(Debug, Default, Clone, Copy)]
pub struct WicThumbnailEncoder;

impl ThumbnailJpegEncoder for WicThumbnailEncoder {
    fn encode_bgra(
        &self,
        bgra: &[u8],
        width: u32,
        height: u32,
        quality: f32,
    ) -> Result<Vec<u8>, ThumbnailError> {
        encode_bgra_to_jpeg_wic(bgra, width, height, quality)
    }
}

/// Codificador JPEG puro Rust via crate `image` (já presente no `Cargo.toml` com `features = ["jpeg"]`),
/// usado em testes determinísticos sem dependência de GPU/WIC.
#[derive(Debug, Default, Clone, Copy)]
pub struct SoftwareJpegThumbnailEncoder;

impl ThumbnailJpegEncoder for SoftwareJpegThumbnailEncoder {
    fn encode_bgra(
        &self,
        bgra: &[u8],
        width: u32,
        height: u32,
        quality: f32,
    ) -> Result<Vec<u8>, ThumbnailError> {
        encode_bgra_to_jpeg_software(bgra, width, height, quality)
    }
}

/// Retorna o codificador padrão da plataforma: WIC nativo no Windows, software JPEG fora do Windows.
pub fn default_thumbnail_encoder() -> Arc<dyn ThumbnailJpegEncoder> {
    #[cfg(windows)]
    {
        Arc::new(WicThumbnailEncoder)
    }
    #[cfg(not(windows))]
    {
        Arc::new(SoftwareJpegThumbnailEncoder)
    }
}

/// Valida dimensões e tamanho do buffer BGRA contíguo (`width * height * 4`).
pub fn validate_bgra_buffer(
    bgra: &[u8],
    width: u32,
    height: u32,
) -> Result<usize, ThumbnailError> {
    if width == 0 || height == 0 {
        return Err(ThumbnailError::InvalidDimensions { width, height });
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or(ThumbnailError::InvalidDimensions { width, height })?;
    if bgra.len() != expected {
        return Err(ThumbnailError::InvalidBufferLen {
            expected,
            actual: bgra.len(),
        });
    }
    Ok(expected)
}

/// Converte buffer contíguo BGRA32 para BGR24 (formato nativo de entrada do codificador JPEG WIC).
pub fn convert_bgra_to_bgr24(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>, ThumbnailError> {
    validate_bgra_buffer(bgra, width, height)?;
    let pixel_count = (width as usize) * (height as usize);
    let mut bgr = Vec::with_capacity(pixel_count * 3);
    for px in bgra.chunks_exact(4) {
        bgr.push(px[0]);
        bgr.push(px[1]);
        bgr.push(px[2]);
    }
    Ok(bgr)
}

/// Converte buffer contíguo BGRA32 para RGB24 (usado pelo encoder JPEG do crate `image`).
pub fn convert_bgra_to_rgb24(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>, ThumbnailError> {
    validate_bgra_buffer(bgra, width, height)?;
    let pixel_count = (width as usize) * (height as usize);
    let mut rgb = Vec::with_capacity(pixel_count * 3);
    for px in bgra.chunks_exact(4) {
        rgb.push(px[2]);
        rgb.push(px[1]);
        rgb.push(px[0]);
    }
    Ok(rgb)
}

/// Codifica BGRA contíguo em JPEG usando o crate `image` (puro Rust, determinístico para testes).
pub fn encode_bgra_to_jpeg_software(
    bgra: &[u8],
    width: u32,
    height: u32,
    quality: f32,
) -> Result<Vec<u8>, ThumbnailError> {
    let rgb = convert_bgra_to_rgb24(bgra, width, height)?;
    let q = (quality.clamp(0.1, 1.0) * 100.0).round() as u8;
    let mut out = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q.clamp(10, 100));
    encoder
        .encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
        .map_err(|e| ThumbnailError::Codec(e.to_string()))?;
    validate_jpeg_markers(&out)?;
    Ok(out)
}

/// Verifica marcadores mínimos JPEG (SOI `FF D8` e EOI `FF D9`).
pub fn validate_jpeg_markers(bytes: &[u8]) -> Result<(), ThumbnailError> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(ThumbnailError::Codec(
            "stream JPEG gerado não possui marcador SOI (FF D8)".to_string(),
        ));
    }
    if bytes[bytes.len() - 2] != 0xFF || bytes[bytes.len() - 1] != 0xD9 {
        return Err(ThumbnailError::Codec(
            "stream JPEG gerado não termina com marcador EOI (FF D9)".to_string(),
        ));
    }
    Ok(())
}

/// Codifica um quadro BGRA (tipicamente 320×180) para JPEG em memória usando **WIC** nativo do Windows.
pub fn encode_bgra_to_jpeg_wic(
    bgra: &[u8],
    width: u32,
    height: u32,
    quality: f32,
) -> Result<Vec<u8>, ThumbnailError> {
    validate_bgra_buffer(bgra, width, height)?;
    #[cfg(windows)]
    {
        win_wic::encode_bgra_to_jpeg_wic_impl(bgra, width, height, quality)
    }
    #[cfg(not(windows))]
    {
        let _ = quality;
        Err(ThumbnailError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
mod win_wic {
    use super::{convert_bgra_to_bgr24, validate_jpeg_markers, ThumbnailError};
    use std::ffi::c_void;
    use windows::Win32::Foundation::{HGLOBAL, RPC_E_CHANGED_MODE};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
        IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapEncoderNoCache,
    };
    use windows::Win32::System::Com::StructuredStorage::{
        CreateStreamOnHGlobal, GetHGlobalFromStream, IPropertyBag2, PROPBAG2,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::core::VARIANT;
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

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

    struct GlobalLockGuard {
        hglobal: HGLOBAL,
        ptr: *mut c_void,
    }

    impl GlobalLockGuard {
        fn lock(hglobal: HGLOBAL) -> Result<Self, ThumbnailError> {
            let ptr = unsafe { GlobalLock(hglobal) };
            if ptr.is_null() {
                return Err(ThumbnailError::Wic("GlobalLock retornou ponteiro nulo".to_string()));
            }
            Ok(Self { hglobal, ptr })
        }

        fn as_ptr(&self) -> *const u8 {
            self.ptr.cast::<u8>()
        }
    }

    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = GlobalUnlock(self.hglobal);
            }
        }
    }

    pub(super) fn encode_bgra_to_jpeg_wic_impl(
        bgra: &[u8],
        width: u32,
        height: u32,
        quality: f32,
    ) -> Result<Vec<u8>, ThumbnailError> {
        let _com = ComScope::enter_mta();
        let bgr24 = convert_bgra_to_bgr24(bgra, width, height)?;
        let stride = width
            .checked_mul(3)
            .ok_or(ThumbnailError::InvalidDimensions { width, height })?;

        let factory: IWICImagingFactory = unsafe {
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
        }
        .map_err(|e| ThumbnailError::Wic(format!("CoCreateInstance(WICImagingFactory): {e}")))?;

        let stream = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }
            .map_err(|e| ThumbnailError::Wic(format!("CreateStreamOnHGlobal: {e}")))?;

        let encoder = unsafe { factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()) }
            .map_err(|e| ThumbnailError::Wic(format!("CreateEncoder(JPEG): {e}")))?;

        unsafe { encoder.Initialize(&stream, WICBitmapEncoderNoCache) }
            .map_err(|e| ThumbnailError::Wic(format!("IWICBitmapEncoder::Initialize: {e}")))?;

        let mut frame_opt: Option<IWICBitmapFrameEncode> = None;
        let mut props_opt: Option<IPropertyBag2> = None;
        unsafe { encoder.CreateNewFrame(&mut frame_opt, &mut props_opt) }
            .map_err(|e| ThumbnailError::Wic(format!("CreateNewFrame: {e}")))?;

        let frame = frame_opt
            .ok_or_else(|| ThumbnailError::Wic("CreateNewFrame retornou frame nulo".to_string()))?;

        if let Some(props) = props_opt.as_ref() {
            let mut name_utf16: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
            let prop_bag = PROPBAG2 {
                pstrName: windows::core::PWSTR::from_raw(name_utf16.as_mut_ptr()),
                ..Default::default()
            };
            let q_val = VARIANT::from(quality.clamp(0.1, 1.0));
            let _ = unsafe { props.Write(1, &prop_bag, &q_val) };
        }

        unsafe { frame.Initialize(props_opt.as_ref()) }
            .map_err(|e| ThumbnailError::Wic(format!("IWICBitmapFrameEncode::Initialize: {e}")))?;

        unsafe { frame.SetSize(width, height) }
            .map_err(|e| ThumbnailError::Wic(format!("SetSize({width}x{height}): {e}")))?;

        let mut pixel_format = GUID_WICPixelFormat24bppBGR;
        unsafe { frame.SetPixelFormat(&mut pixel_format) }
            .map_err(|e| ThumbnailError::Wic(format!("SetPixelFormat(24bppBGR): {e}")))?;

        unsafe { frame.WritePixels(height, stride, &bgr24) }
            .map_err(|e| ThumbnailError::Wic(format!("WritePixels: {e}")))?;

        unsafe { frame.Commit() }
            .map_err(|e| ThumbnailError::Wic(format!("IWICBitmapFrameEncode::Commit: {e}")))?;

        unsafe { encoder.Commit() }
            .map_err(|e| ThumbnailError::Wic(format!("IWICBitmapEncoder::Commit: {e}")))?;

        let hglobal = unsafe { GetHGlobalFromStream(&stream) }
            .map_err(|e| ThumbnailError::Wic(format!("GetHGlobalFromStream: {e}")))?;
        let byte_len = unsafe { GlobalSize(hglobal) };
        if byte_len == 0 {
            return Err(ThumbnailError::Wic(
                "stream WIC JPEG retornou 0 bytes".to_string(),
            ));
        }

        let guard = GlobalLockGuard::lock(hglobal)?;
        let raw_slice = unsafe { std::slice::from_raw_parts(guard.as_ptr(), byte_len) };

        // GlobalSize pode arredondar para cima o bloco alocado; aparamos no marcador EOI (FF D9) se necessário.
        let mut jpeg_bytes = raw_slice.to_vec();
        if jpeg_bytes.len() >= 2 && (jpeg_bytes[jpeg_bytes.len() - 2] != 0xFF || jpeg_bytes[jpeg_bytes.len() - 1] != 0xD9) {
            if let Some(eoi_pos) = jpeg_bytes.windows(2).rposition(|w| w == [0xFF, 0xD9]) {
                jpeg_bytes.truncate(eoi_pos + 2);
            }
        }
        drop(guard);

        validate_jpeg_markers(&jpeg_bytes)?;
        Ok(jpeg_bytes)
    }
}

/// Máquina de estados determinística dos 2 slots STAGING de 320×180 (seções 2.1 e 10).
/// Permite validar em testes sem GPU a política de pular amostras quando ambos os slots estão ocupados
/// e adiar sem flush quando o driver retorna `DXGI_ERROR_WAS_STILL_DRAWING`.
#[derive(Debug, Clone)]
pub struct ThumbnailStagingPool {
    slots: [Option<ThumbnailSlotMeta>; THUMBNAIL_STAGING_SLOT_COUNT],
    next_submit_slot: usize,
    skipped_busy: u64,
    still_drawing_deferrals: u64,
}

impl Default for ThumbnailStagingPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ThumbnailStagingPool {
    pub fn new() -> Self {
        Self {
            slots: [None; THUMBNAIL_STAGING_SLOT_COUNT],
            next_submit_slot: 0,
            skipped_busy: 0,
            still_drawing_deferrals: 0,
        }
    }

    pub fn occupied_count(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }

    pub fn skipped_busy_count(&self) -> u64 {
        self.skipped_busy
    }

    pub fn still_drawing_deferrals(&self) -> u64 {
        self.still_drawing_deferrals
    }

    /// Tenta adquirir um dos 2 slots STAGING; se ambos ocupados, pula imediatamente sem bloquear.
    pub fn try_acquire(&mut self, meta: ThumbnailSlotMeta) -> Option<usize> {
        let free = (0..THUMBNAIL_STAGING_SLOT_COUNT)
            .map(|offset| (self.next_submit_slot + offset) % THUMBNAIL_STAGING_SLOT_COUNT)
            .find(|&idx| self.slots[idx].is_none());
        match free {
            Some(idx) => {
                self.slots[idx] = Some(meta);
                self.next_submit_slot = (idx + 1) % THUMBNAIL_STAGING_SLOT_COUNT;
                Some(idx)
            }
            None => {
                self.skipped_busy = self.skipped_busy.saturating_add(1);
                None
            }
        }
    }

    /// Registra adiamento por `DXGI_ERROR_WAS_STILL_DRAWING`, mantendo o slot ocupado sem flush.
    pub fn record_still_drawing(&mut self, slot_index: usize) {
        if slot_index < THUMBNAIL_STAGING_SLOT_COUNT && self.slots[slot_index].is_some() {
            self.still_drawing_deferrals = self.still_drawing_deferrals.saturating_add(1);
        }
    }

    /// Libera o slot após `Unmap` e devolve os metadados originais (PTS, geração, segmento).
    pub fn complete_slot(&mut self, slot_index: usize) -> Option<ThumbnailSlotMeta> {
        if slot_index < THUMBNAIL_STAGING_SLOT_COUNT {
            self.slots[slot_index].take()
        } else {
            None
        }
    }

    /// Invalida slots pertencentes a gerações anteriores (ex.: pausa por perda de foco).
    pub fn invalidate_generation(&mut self, active_generation: u64) {
        for slot in &mut self.slots {
            if let Some(meta) = slot {
                if meta.generation != active_generation {
                    *slot = None;
                }
            }
        }
    }
}

/// Trabalho enviado à fila limitada fora do caminho crítico de gravação para codificar JPEG 320×180.
#[derive(Debug, Clone)]
pub struct ThumbnailEncodeJob {
    pub session_id: i64,
    pub segment_id: Option<i64>,
    pub seq: u32,
    pub generation: u64,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub bgra_bytes: Vec<u8>,
}

/// Resultado de tentativa não-bloqueante de enfileirar uma miniatura para codificação.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailEnqueueOutcome {
    Enqueued,
    DroppedBackpressure,
    WorkerStopped,
}

/// Miniatura codificada (e opcionalmente persistida atomicamente em `thumbs/`).
#[derive(Debug, Clone)]
pub struct EncodedThumbnailResult {
    pub session_id: i64,
    pub segment_id: Option<i64>,
    pub seq: u32,
    pub generation: u64,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub jpeg_bytes: Vec<u8>,
    pub persisted: Option<NewThumbnailParams>,
}

impl EncodedThumbnailResult {
    pub fn to_payload(&self) -> ThumbnailPayload {
        ThumbnailPayload {
            timestamp_ms: self.timestamp_ms,
            width: self.width,
            height: self.height,
            jpeg_bytes: self.jpeg_bytes.clone(),
        }
    }
}

/// Métricas operacionais do worker assíncrono de miniaturas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThumbnailWorkerMetrics {
    pub enqueued: u64,
    pub completed: u64,
    pub dropped_backpressure: u64,
    pub encode_errors: u64,
    pub persisted: u64,
    pub persist_errors: u64,
}

struct SharedMetrics {
    enqueued: AtomicU64,
    completed: AtomicU64,
    dropped_backpressure: AtomicU64,
    encode_errors: AtomicU64,
    persisted: AtomicU64,
    persist_errors: AtomicU64,
}

impl SharedMetrics {
    fn new() -> Self {
        Self {
            enqueued: AtomicU64::new(0),
            completed: AtomicU64::new(0),
            dropped_backpressure: AtomicU64::new(0),
            encode_errors: AtomicU64::new(0),
            persisted: AtomicU64::new(0),
            persist_errors: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> ThumbnailWorkerMetrics {
        ThumbnailWorkerMetrics {
            enqueued: self.enqueued.load(Ordering::Relaxed),
            completed: self.completed.load(Ordering::Relaxed),
            dropped_backpressure: self.dropped_backpressure.load(Ordering::Relaxed),
            encode_errors: self.encode_errors.load(Ordering::Relaxed),
            persisted: self.persisted.load(Ordering::Relaxed),
            persist_errors: self.persist_errors.load(Ordering::Relaxed),
        }
    }
}

/// Worker dedicado fora do caminho crítico de gravação com fila estritamente limitada
/// (`crossbeam_channel::bounded`, padrão = 2) que descarta sob backpressure sem jamais bloquear
/// a captura de vídeo ou o `SegmentWriter`.
pub struct ThumbnailWorker {
    job_tx: Option<Sender<ThumbnailEncodeJob>>,
    result_rx: Receiver<EncodedThumbnailResult>,
    metrics: Arc<SharedMetrics>,
    handle: Option<JoinHandle<()>>,
}

impl ThumbnailWorker {
    pub fn spawn(
        queue_capacity: usize,
        quality: f32,
        encoder: Arc<dyn ThumbnailJpegEncoder>,
        managed_root: Option<ManagedBufferRoot>,
    ) -> Result<Self, ThumbnailError> {
        let cap = queue_capacity.max(1);
        let (job_tx, job_rx) = bounded::<ThumbnailEncodeJob>(cap);
        let (result_tx, result_rx) = bounded::<EncodedThumbnailResult>(cap.saturating_mul(4).max(8));
        let metrics = Arc::new(SharedMetrics::new());
        let worker_metrics = Arc::clone(&metrics);
        let clamped_quality = quality.clamp(0.1, 1.0);

        let handle = thread::Builder::new()
            .name("izanagi-thumb-enc".to_string())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    match encoder.encode_bgra(&job.bgra_bytes, job.width, job.height, clamped_quality)
                    {
                        Ok(jpeg_bytes) => {
                            let mut persisted = None;
                            if let Some(root) = managed_root.as_ref() {
                                let payload = ThumbnailPayload {
                                    timestamp_ms: job.timestamp_ms,
                                    width: job.width,
                                    height: job.height,
                                    jpeg_bytes: jpeg_bytes.clone(),
                                };
                                match write_thumbnail_atomic_unsynced(
                                    root,
                                    job.session_id,
                                    job.seq,
                                    &payload,
                                ) {
                                    Ok(params) => {
                                        worker_metrics.persisted.fetch_add(1, Ordering::Relaxed);
                                        persisted = Some(params);
                                    }
                                    Err(_) => {
                                        worker_metrics
                                            .persist_errors
                                            .fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                            worker_metrics.completed.fetch_add(1, Ordering::Relaxed);
                            let _ = result_tx.try_send(EncodedThumbnailResult {
                                session_id: job.session_id,
                                segment_id: job.segment_id,
                                seq: job.seq,
                                generation: job.generation,
                                timestamp_ms: job.timestamp_ms,
                                width: job.width,
                                height: job.height,
                                jpeg_bytes,
                                persisted,
                            });
                        }
                        Err(_) => {
                            worker_metrics.encode_errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })
            .map_err(|e| ThumbnailError::Codec(format!("falha ao iniciar thread de miniaturas: {e}")))?;

        Ok(Self {
            job_tx: Some(job_tx),
            result_rx,
            metrics,
            handle: Some(handle),
        })
    }

    /// Enfileira sem bloquear (`try_send`): se a fila estiver cheia, descarta imediatamente sob backpressure.
    pub fn try_submit(&self, job: ThumbnailEncodeJob) -> ThumbnailEnqueueOutcome {
        let Some(tx) = self.job_tx.as_ref() else {
            return ThumbnailEnqueueOutcome::WorkerStopped;
        };
        match tx.try_send(job) {
            Ok(()) => {
                self.metrics.enqueued.fetch_add(1, Ordering::Relaxed);
                ThumbnailEnqueueOutcome::Enqueued
            }
            Err(TrySendError::Full(_)) => {
                self.metrics
                    .dropped_backpressure
                    .fetch_add(1, Ordering::Relaxed);
                ThumbnailEnqueueOutcome::DroppedBackpressure
            }
            Err(TrySendError::Disconnected(_)) => ThumbnailEnqueueOutcome::WorkerStopped,
        }
    }

    /// Drena resultados já prontos sem bloquear.
    pub fn poll_results(&self) -> Vec<EncodedThumbnailResult> {
        let mut out = Vec::new();
        while let Ok(item) = self.result_rx.try_recv() {
            out.push(item);
        }
        out
    }

    pub fn results_receiver(&self) -> &Receiver<EncodedThumbnailResult> {
        &self.result_rx
    }

    pub fn metrics(&self) -> ThumbnailWorkerMetrics {
        self.metrics.snapshot()
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.job_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ThumbnailWorker {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Persiste atomicamente uma miniatura JPEG 320×180 em `s<session_id>/thumbs/<seq>-<timestamp_ms>.jpg`
/// (sem `sync_all`) e associa ao segmento `ready` no SQLite. Se o segmento tiver sido evicted
/// concorrentemente pela FIFO antes do registro, remove o arquivo imediatamente para não deixar órfão.
pub fn persist_thumbnail_and_register(
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    session_id: i64,
    segment_id: i64,
    seq: u32,
    payload: &ThumbnailPayload,
) -> Result<Option<ThumbnailRecord>, StoreError> {
    let written = write_thumbnail_atomic_unsynced(managed_root, session_id, seq, payload)?;
    match index.attach_thumbnail_to_ready_segment(segment_id, &written)? {
        Some(thumbnail_id) => Ok(Some(ThumbnailRecord {
            thumbnail_id,
            segment_id,
            session_id,
            timestamp_ms: written.timestamp_ms,
            rel_path: written.rel_path,
            size_bytes: written.size_bytes,
            width: written.width,
            height: written.height,
        })),
        None => {
            if let Ok(abs) = managed_root.resolve_safe_rel_path(&written.rel_path) {
                let _ = remove_file_with_retry(&abs);
            }
            Ok(None)
        }
    }
}

/// Gera uma textura sintética BGRA 320×180 (ou dimensões arbitrárias) útil para testes e fixtures.
pub fn generate_synthetic_bgra_frame(width: u32, height: u32, seed: u8) -> Vec<u8> {
    let mut buf = vec![0u8; (width as usize) * (height as usize) * 4];
    for y in 0..height {
        for x in 0..width {
            let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
            let b = ((x.wrapping_mul(3) + u32::from(seed)) & 0xFF) as u8;
            let g = ((y.wrapping_mul(5) + u32::from(seed).wrapping_mul(2)) & 0xFF) as u8;
            let r = (((x ^ y) + u32::from(seed).wrapping_mul(7)) & 0xFF) as u8;
            buf[idx] = b;
            buf[idx + 1] = g;
            buf[idx + 2] = r;
            buf[idx + 3] = 255;
        }
    }
    buf
}

/// Verifica se as dimensões coincidem com a especificação de miniaturas 320×180.
pub const fn is_standard_thumbnail_size(width: u32, height: u32) -> bool {
    (width == THUMBNAIL_WIDTH && height == THUMBNAIL_HEIGHT) || (width == 160 && height == 90)
}

#[test]
fn jpeg_dimensions_for_new_and_legacy_frames() {
    assert_eq!((THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT), (320, 180));
    for (w, h) in [(THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT), (160, 90)] {
        let frame = generate_synthetic_bgra_frame(w, h, 12);
        let jpeg = default_thumbnail_encoder()
            .encode_bgra(&frame, w, h, DEFAULT_THUMBNAIL_JPEG_QUALITY).unwrap();
        let img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
        assert_eq!((img.width(), img.height()), (w, h));
        assert!(is_standard_thumbnail_size(w, h));
    }
}
