#[cfg(not(windows))]
use crate::audio::process_loopback::CapturedAudioEvent;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(not(windows))]
use std::sync::Arc;
use std::sync::Mutex;

/// Telemetria leve compartilhada entre a captura ativa de microfone e o teste de volume (VU meter).
/// Evita abrir uma segunda instância WASAPI quando já existe gravação de microfone ativa.
#[derive(Debug, Default)]
pub struct ActiveMicTelemetry {
    active: AtomicBool,
    peak_bits: AtomicU32,
    device_name: Mutex<Option<String>>,
}

impl ActiveMicTelemetry {
    pub fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
            device_name: Mutex::new(None),
        }
    }

    pub fn set_active_device(&self, name: Option<String>) {
        if let Ok(mut guard) = self.device_name.lock() {
            *guard = name;
        }
        self.active.store(true, Ordering::Release);
    }

    pub fn publish_peak(&self, peak: f32) {
        let safe = if peak.is_finite() && peak >= 0.0 {
            peak
        } else {
            0.0
        };
        self.peak_bits.store(safe.to_bits(), Ordering::Relaxed);
    }

    pub fn set_inactive(&self) {
        self.active.store(false, Ordering::Release);
        self.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        if let Ok(mut guard) = self.device_name.lock() {
            *guard = None;
        }
    }

    /// Retorna `Some((pico_linear_bruto, nome_dispositivo))` somente quando o microfone da
    /// gravação está efetivamente ativo no momento.
    pub fn read_snapshot(&self) -> Option<(f32, Option<String>)> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        let peak = f32::from_bits(self.peak_bits.load(Ordering::Relaxed));
        let name = self.device_name.lock().ok().and_then(|g| g.clone());
        Some((peak, name))
    }
}

/// Amostra pontual retornada pelo medidor sob demanda de microfone.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MicMeterSample {
    pub peak_linear: f32,
    pub device_name: Option<String>,
    pub error: Option<String>,
}

/// Configuração do endpoint de captura de microfone (`eCapture`, modo compartilhado).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicrophoneConfig {
    /// Exige escolha explícita do usuário (`false` por padrão, seção 1).
    pub enabled: bool,
    /// Mute de privacidade em tempo real (mantém trilha contínua em silêncio).
    pub muted: bool,
    /// ID de endpoint WASAPI escolhido; `None` usa o endpoint `eCapture` padrão do Windows.
    pub device_id: Option<String>,
}

impl Default for MicrophoneConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            muted: false,
            device_id: None,
        }
    }
}

/// Estado observável do microfone para a UI e para o cálculo do `source_mask`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MicrophoneStatus {
    Disabled,
    Active {
        device_id: String,
        sample_rate: u32,
        channels: u16,
    },
    Missing {
        reason: String,
    },
    AccessDenied {
        reason: String,
    },
    DeviceInvalidated {
        reason: String,
    },
}

impl MicrophoneStatus {
    /// Retorna `true` apenas quando há captura de microfone realmente ativa (habilitada e sem falha).
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Active { .. })
    }
}

/// Informações básicas de um endpoint `eCapture` listado via WASAPI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureDeviceInfo {
    pub device_id: String,
    pub is_default: bool,
}

/// Lista endpoints `eCapture` ativos no Windows (vazio fora do Windows).
pub fn list_microphone_devices() -> Vec<CaptureDeviceInfo> {
    #[cfg(windows)]
    {
        win_mic::list_capture_devices_win()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Capturador dedicado de microfone via WASAPI `eCapture` (modo compartilhado).
/// Nunca recorre ao loopback global do dispositivo de saída (`eRender`).
#[cfg(windows)]
pub use win_mic::{MicrophoneCapturer, OnDemandMicMeter};

#[cfg(not(windows))]
#[derive(Debug)]
pub struct MicrophoneCapturer {
    config: MicrophoneConfig,
    status: MicrophoneStatus,
    telemetry: Option<Arc<ActiveMicTelemetry>>,
}

#[cfg(not(windows))]
impl MicrophoneCapturer {
    pub fn start(config: MicrophoneConfig) -> Self {
        Self::start_with_telemetry(config, None)
    }

    pub fn start_with_telemetry(
        config: MicrophoneConfig,
        telemetry: Option<Arc<ActiveMicTelemetry>>,
    ) -> Self {
        if let Some(ref t) = telemetry {
            t.set_inactive();
        }
        let status = if !config.enabled {
            MicrophoneStatus::Disabled
        } else {
            MicrophoneStatus::Missing {
                reason: "captura WASAPI de microfone requer Windows 10/11".to_string(),
            }
        };
        Self {
            config,
            status,
            telemetry,
        }
    }

    pub fn config(&self) -> &MicrophoneConfig {
        &self.config
    }

    pub fn status(&self) -> MicrophoneStatus {
        self.status.clone()
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.config.muted = muted;
    }

    pub fn drain_events(&self) -> Vec<CapturedAudioEvent> {
        Vec::new()
    }

    pub fn stop(&mut self) {
        if let Some(ref t) = self.telemetry {
            t.set_inactive();
        }
        self.status = MicrophoneStatus::Disabled;
    }
}

#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct OnDemandMicMeter {
    running: bool,
}

#[cfg(not(windows))]
impl OnDemandMicMeter {
    pub fn new() -> Self {
        Self { running: false }
    }

    pub fn ensure_started(&mut self) {
        self.running = true;
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn sample(&self) -> MicMeterSample {
        MicMeterSample {
            peak_linear: 0.0,
            device_name: None,
            error: Some("Teste de microfone WASAPI requer Windows 10/11".to_string()),
        }
    }

    pub fn stop(&mut self) {
        self.running = false;
    }
}

#[cfg(windows)]
mod win_mic {
    use super::{
        ActiveMicTelemetry, CaptureDeviceInfo, MicMeterSample, MicrophoneConfig, MicrophoneStatus,
    };
    use crate::audio::process_loopback::{
        decode_pcm_packet_to_stereo_f32, CapturedAudioEvent, PcmFormat,
    };
    use crate::audio::resample::{PacketTimingFlags, AUDIO_CHANNELS};
    use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};
    use windows::core::{GUID, HRESULT, PCWSTR};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{E_ACCESSDENIED, RPC_E_CHANGED_MODE};
    use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
    use windows::Win32::Media::Audio::{
        eCapture, eCommunications, eConsole, IAudioCaptureClient, IAudioClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
        DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

    const WAVE_FORMAT_PCM_TAG: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID: GUID =
        GUID::from_u128(0x0000_0003_0000_0010_8000_00AA_0038_9B71);
    const HR_AUDCLNT_E_DEVICE_INVALIDATED: HRESULT = HRESULT(0x8889_0004_u32 as i32);
    const HR_AUDCLNT_E_SERVICE_NOT_RUNNING: HRESULT = HRESULT(0x8889_0010_u32 as i32);
    const HR_ERROR_NOT_FOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);
    const MIC_QUEUE_CAP: usize = 32;
    const DEFAULT_DEVICE_POLL_INTERVAL: Duration = Duration::from_millis(500);

    struct ComMtaScope {
        should_uninit: bool,
    }

    impl ComMtaScope {
        fn enter() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let should_uninit = hr.is_ok() && hr != RPC_E_CHANGED_MODE;
            Self { should_uninit }
        }
    }

    impl Drop for ComMtaScope {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    fn parse_mic_wave_format(ptr: *const WAVEFORMATEX) -> Option<PcmFormat> {
        if ptr.is_null() {
            return None;
        }
        let wf = unsafe { *ptr };
        let is_float = if wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT_TAG {
            true
        } else if wf.wFormatTag == WAVE_FORMAT_PCM_TAG {
            false
        } else if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE_TAG && usize::from(wf.cbSize) >= 22 {
            let ext = unsafe { &*(ptr.cast::<WAVEFORMATEXTENSIBLE>()) };
            let sub = ext.SubFormat;
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT_GUID
        } else {
            false
        };

        Some(PcmFormat {
            channels: wf.nChannels,
            sample_rate: wf.nSamplesPerSec,
            bits_per_sample: wf.wBitsPerSample,
            block_align: wf.nBlockAlign,
            is_float,
        })
    }

    fn read_device_id(device: &IMMDevice) -> String {
        unsafe {
            match device.GetId() {
                Ok(pwstr) => {
                    let s = pwstr.to_string().unwrap_or_default();
                    if !pwstr.0.is_null() {
                        CoTaskMemFree(Some(pwstr.0.cast::<c_void>()));
                    }
                    s
                }
                Err(_) => String::new(),
            }
        }
    }

    fn read_device_friendly_name(device: &IMMDevice) -> Option<String> {
        unsafe {
            let store: IPropertyStore = device.OpenPropertyStore(STGM_READ).ok()?;
            let pv = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
            let s = pv.to_string();
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    }

    fn query_default_capture_id(enumerator: &IMMDeviceEnumerator) -> Option<String> {
        let dev = unsafe {
            enumerator
                .GetDefaultAudioEndpoint(eCapture, eCommunications)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                .ok()?
        };
        let id = read_device_id(&dev);
        if id.is_empty() {
            None
        } else {
            Some(id)
        }
    }

    pub(super) fn list_capture_devices_win() -> Vec<CaptureDeviceInfo> {
        let _com = ComMtaScope::enter();
        let enumerator: IMMDeviceEnumerator =
            match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                Ok(e) => e,
                Err(_) => return Vec::new(),
            };

        let default_id = query_default_capture_id(&enumerator).unwrap_or_default();

        let Ok(collection) =
            (unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) })
        else {
            return Vec::new();
        };

        let count = unsafe { collection.GetCount().unwrap_or(0) };
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(dev) = unsafe { collection.Item(i) } {
                let id = read_device_id(&dev);
                if !id.is_empty() {
                    let is_default = id == default_id;
                    out.push(CaptureDeviceInfo {
                        device_id: id,
                        is_default,
                    });
                }
            }
        }
        out
    }

    /// Captura de microfone dedicada em thread MTA usando WASAPI `eCapture` compartilhado.
    pub struct MicrophoneCapturer {
        config: MicrophoneConfig,
        stop_flag: Arc<AtomicBool>,
        muted_flag: Arc<AtomicBool>,
        status: Arc<Mutex<MicrophoneStatus>>,
        telemetry: Option<Arc<ActiveMicTelemetry>>,
        rx: Option<Receiver<CapturedAudioEvent>>,
        join: Option<JoinHandle<()>>,
    }

    impl MicrophoneCapturer {
        pub fn start(config: MicrophoneConfig) -> Self {
            Self::start_with_telemetry(config, None)
        }

        pub fn start_with_telemetry(
            config: MicrophoneConfig,
            telemetry: Option<Arc<ActiveMicTelemetry>>,
        ) -> Self {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let muted_flag = Arc::new(AtomicBool::new(config.muted));

            if !config.enabled {
                if let Some(ref t) = telemetry {
                    t.set_inactive();
                }
                return Self {
                    config,
                    stop_flag,
                    muted_flag,
                    status: Arc::new(Mutex::new(MicrophoneStatus::Disabled)),
                    telemetry,
                    rx: None,
                    join: None,
                };
            }

            let status = Arc::new(Mutex::new(MicrophoneStatus::Missing {
                reason: "inicializando endpoint eCapture".to_string(),
            }));
            let (tx, rx) = bounded::<CapturedAudioEvent>(MIC_QUEUE_CAP);

            let worker_stop = Arc::clone(&stop_flag);
            let worker_muted = Arc::clone(&muted_flag);
            let worker_status = Arc::clone(&status);
            let worker_telemetry = telemetry.clone();
            let device_id = config.device_id.clone();

            let join = thread::Builder::new()
                .name("izanagi-mic-capture".to_string())
                .spawn(move || {
                    run_microphone_worker(
                        device_id,
                        worker_stop,
                        worker_muted,
                        worker_status,
                        worker_telemetry,
                        tx,
                    );
                })
                .ok();

            Self {
                config,
                stop_flag,
                muted_flag,
                status,
                telemetry,
                rx: Some(rx),
                join,
            }
        }

        pub fn config(&self) -> &MicrophoneConfig {
            &self.config
        }

        pub fn status(&self) -> MicrophoneStatus {
            self.status
                .lock()
                .map(|g| g.clone())
                .unwrap_or(MicrophoneStatus::Disabled)
        }

        pub fn set_muted(&mut self, muted: bool) {
            self.config.muted = muted;
            self.muted_flag.store(muted, Ordering::Release);
        }

        pub fn drain_events(&self) -> Vec<CapturedAudioEvent> {
            let mut out = Vec::new();
            if let Some(ref rx) = self.rx {
                while let Ok(ev) = rx.try_recv() {
                    out.push(ev);
                }
            }
            out
        }

        pub fn stop(&mut self) {
            self.stop_flag.store(true, Ordering::Release);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
            if let Some(ref t) = self.telemetry {
                t.set_inactive();
            }
            if let Ok(mut guard) = self.status.lock() {
                *guard = MicrophoneStatus::Disabled;
            }
        }
    }

    impl Drop for MicrophoneCapturer {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn set_status(slot: &Arc<Mutex<MicrophoneStatus>>, next: MicrophoneStatus) {
        if let Ok(mut guard) = slot.lock() {
            *guard = next;
        }
    }

    fn run_microphone_worker(
        requested_device_id: Option<String>,
        stop_flag: Arc<AtomicBool>,
        muted_flag: Arc<AtomicBool>,
        status: Arc<Mutex<MicrophoneStatus>>,
        telemetry: Option<Arc<ActiveMicTelemetry>>,
        tx: Sender<CapturedAudioEvent>,
    ) {
        let _com = ComMtaScope::enter();
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        }

        let enumerator: IMMDeviceEnumerator =
            match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                Ok(e) => e,
                Err(err) => {
                    set_status(
                        &status,
                        MicrophoneStatus::Missing {
                            reason: format!("IMMDeviceEnumerator indisponível: {err}"),
                        },
                    );
                    return;
                }
            };

        let follow_default = requested_device_id
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);

        while !stop_flag.load(Ordering::Acquire) {
            let device_res: windows::core::Result<IMMDevice> = match requested_device_id.as_deref()
            {
                Some(id) if !id.trim().is_empty() => {
                    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                    unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
                }
                _ => unsafe {
                    enumerator
                        .GetDefaultAudioEndpoint(eCapture, eCommunications)
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                },
            };

            let device = match device_res {
                Ok(d) => d,
                Err(err) if err.code() == E_ACCESSDENIED => {
                    set_status(
                        &status,
                        MicrophoneStatus::AccessDenied {
                            reason: format!("permissão de microfone negada pelo sistema: {err}"),
                        },
                    );
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
                Err(err) => {
                    let reason = if err.code() == HR_ERROR_NOT_FOUND {
                        "nenhum microfone eCapture ativo encontrado".to_string()
                    } else {
                        format!("falha ao abrir endpoint eCapture: {err}")
                    };
                    set_status(&status, MicrophoneStatus::Missing { reason });
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };

            let active_id = read_device_id(&device);
            let friendly_name = read_device_friendly_name(&device);
            let outcome = run_single_mic_session(
                &enumerator,
                &device,
                &active_id,
                friendly_name.as_deref(),
                follow_default,
                &stop_flag,
                &muted_flag,
                &status,
                telemetry.as_deref(),
                &tx,
            );
            if let Some(ref t) = telemetry {
                t.set_inactive();
            }

            match outcome {
                MicSessionOutcome::Stopped => break,
                MicSessionOutcome::RebindRequested | MicSessionOutcome::Invalidated => {
                    let _ = tx.try_send(CapturedAudioEvent::StreamLost {
                        reason: "dispositivo de microfone alterado ou invalidado".to_string(),
                    });
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(200));
                }
                MicSessionOutcome::AccessDenied(msg) => {
                    set_status(&status, MicrophoneStatus::AccessDenied { reason: msg });
                    thread::sleep(Duration::from_millis(500));
                }
                MicSessionOutcome::Error(msg) => {
                    set_status(&status, MicrophoneStatus::Missing { reason: msg });
                    thread::sleep(Duration::from_millis(300));
                }
            }
        }
    }

    enum MicSessionOutcome {
        Stopped,
        RebindRequested,
        Invalidated,
        AccessDenied(String),
        Error(String),
    }

    #[allow(clippy::too_many_arguments)]
    fn run_single_mic_session(
        enumerator: &IMMDeviceEnumerator,
        device: &IMMDevice,
        active_id: &str,
        friendly_name: Option<&str>,
        follow_default: bool,
        stop_flag: &AtomicBool,
        muted_flag: &AtomicBool,
        status: &Arc<Mutex<MicrophoneStatus>>,
        telemetry: Option<&ActiveMicTelemetry>,
        tx: &Sender<CapturedAudioEvent>,
    ) -> MicSessionOutcome {
        let audio_client: IAudioClient = match unsafe { device.Activate(CLSCTX_ALL, None) } {
            Ok(c) => c,
            Err(e) if e.code() == E_ACCESSDENIED => {
                return MicSessionOutcome::AccessDenied(format!(
                    "acesso negado ao ativar IAudioClient do microfone: {e}"
                ));
            }
            Err(e) => {
                return MicSessionOutcome::Error(format!(
                    "falha ao ativar IAudioClient do microfone: {e}"
                ));
            }
        };

        let mix_ptr = match unsafe { audio_client.GetMixFormat() } {
            Ok(p) => p,
            Err(e) => {
                return MicSessionOutcome::Error(format!(
                    "GetMixFormat do microfone falhou: {e}"
                ));
            }
        };

        let Some(pcm_fmt) = parse_mic_wave_format(mix_ptr) else {
            unsafe {
                CoTaskMemFree(Some(mix_ptr.cast::<c_void>()));
            }
            return MicSessionOutcome::Error("MixFormat do microfone inválido".to_string());
        };

        // Captura eCapture pura em modo compartilhado (SEM AUDCLNT_STREAMFLAGS_LOOPBACK).
        let init_res = unsafe {
            audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 200_000, 0, mix_ptr, None)
        };
        unsafe {
            CoTaskMemFree(Some(mix_ptr.cast::<c_void>()));
        }

        if let Err(e) = init_res {
            if e.code() == E_ACCESSDENIED {
                return MicSessionOutcome::AccessDenied(format!(
                    "acesso negado ao inicializar microfone: {e}"
                ));
            }
            if e.code() == HR_AUDCLNT_E_DEVICE_INVALIDATED
                || e.code() == HR_AUDCLNT_E_SERVICE_NOT_RUNNING
            {
                set_status(
                    status,
                    MicrophoneStatus::DeviceInvalidated {
                        reason: e.to_string(),
                    },
                );
                return MicSessionOutcome::Invalidated;
            }
            return MicSessionOutcome::Error(format!(
                "IAudioClient::Initialize do microfone falhou: {e}"
            ));
        }

        let capture_client: IAudioCaptureClient = match unsafe { audio_client.GetService() } {
            Ok(c) => c,
            Err(e) => {
                return MicSessionOutcome::Error(format!(
                    "GetService<IAudioCaptureClient> do microfone falhou: {e}"
                ));
            }
        };

        if let Err(e) = unsafe { audio_client.Start() } {
            return MicSessionOutcome::Error(format!(
                "IAudioClient::Start do microfone falhou: {e}"
            ));
        }

        set_status(
            status,
            MicrophoneStatus::Active {
                device_id: active_id.to_string(),
                sample_rate: pcm_fmt.sample_rate,
                channels: pcm_fmt.channels,
            },
        );
        if let Some(t) = telemetry {
            t.set_active_device(friendly_name.map(|s| s.to_string()));
        }

        let mut scratch: Vec<[f32; AUDIO_CHANNELS]> = Vec::with_capacity(1024);
        let mut last_default_check = Instant::now();

        while !stop_flag.load(Ordering::Acquire) {
            if follow_default && last_default_check.elapsed() >= DEFAULT_DEVICE_POLL_INTERVAL {
                last_default_check = Instant::now();
                if let Some(current_default) = query_default_capture_id(enumerator) {
                    if !current_default.is_empty() && current_default != active_id {
                        unsafe {
                            let _ = audio_client.Stop();
                        }
                        return MicSessionOutcome::RebindRequested;
                    }
                }
            }

            loop {
                let packet_frames = match unsafe { capture_client.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e)
                        if e.code() == HR_AUDCLNT_E_DEVICE_INVALIDATED
                            || e.code() == HR_AUDCLNT_E_SERVICE_NOT_RUNNING =>
                    {
                        unsafe {
                            let _ = audio_client.Stop();
                        }
                        set_status(
                            status,
                            MicrophoneStatus::DeviceInvalidated {
                                reason: e.to_string(),
                            },
                        );
                        return MicSessionOutcome::Invalidated;
                    }
                    Err(e) => {
                        unsafe {
                            let _ = audio_client.Stop();
                        }
                        return MicSessionOutcome::Error(format!(
                            "GetNextPacketSize do microfone falhou: {e}"
                        ));
                    }
                };

                if packet_frames == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = null_mut();
                let mut num_frames: u32 = 0;
                let mut raw_flags: u32 = 0;
                let mut dev_pos: u64 = 0;
                let mut qpc_pos: u64 = 0;

                if let Err(e) = unsafe {
                    capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut num_frames,
                        &mut raw_flags,
                        Some(&mut dev_pos),
                        Some(&mut qpc_pos),
                    )
                } {
                    unsafe {
                        let _ = audio_client.Stop();
                    }
                    if e.code() == HR_AUDCLNT_E_DEVICE_INVALIDATED {
                        set_status(
                            status,
                            MicrophoneStatus::DeviceInvalidated {
                                reason: e.to_string(),
                            },
                        );
                        return MicSessionOutcome::Invalidated;
                    }
                    return MicSessionOutcome::Error(format!(
                        "GetBuffer do microfone falhou: {e}"
                    ));
                }

                let is_muted = muted_flag.load(Ordering::Acquire);
                let hw_silent = (raw_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                    || data_ptr.is_null();
                let flags = PacketTimingFlags {
                    silent: is_muted || hw_silent,
                    data_discontinuity: (raw_flags
                        & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32))
                        != 0,
                    timestamp_error: (raw_flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32))
                        != 0,
                };

                if num_frames > 0 {
                    if !hw_silent {
                        let byte_len =
                            (num_frames as usize).saturating_mul(usize::from(pcm_fmt.block_align));
                        let raw_slice = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                        decode_pcm_packet_to_stereo_f32(
                            raw_slice,
                            num_frames as usize,
                            &pcm_fmt,
                            &mut scratch,
                        );
                        if let Some(t) = telemetry {
                            let mut peak = 0.0f32;
                            for frame in &scratch {
                                peak = peak.max(frame[0].abs()).max(frame[1].abs());
                            }
                            t.publish_peak(peak);
                        }
                        if is_muted {
                            for frame in &mut scratch {
                                *frame = [0.0, 0.0];
                            }
                        }
                    } else {
                        if let Some(t) = telemetry {
                            t.publish_peak(0.0);
                        }
                        scratch.clear();
                        scratch.resize(num_frames as usize, [0.0, 0.0]);
                    }

                    let qpc_100ns = if qpc_pos > 0 && !flags.timestamp_error {
                        i64::try_from(qpc_pos).ok()
                    } else {
                        None
                    };

                    let ev = CapturedAudioEvent::Packet {
                        frames_stereo: scratch.clone(),
                        sample_rate: pcm_fmt.sample_rate,
                        device_position: dev_pos,
                        qpc_100ns,
                        flags,
                    };
                    if let Err(TrySendError::Disconnected(_)) = tx.try_send(ev) {
                        let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };
                        unsafe {
                            let _ = audio_client.Stop();
                        }
                        return MicSessionOutcome::Stopped;
                    }
                }

                let _ = unsafe { capture_client.ReleaseBuffer(num_frames) };
            }

            thread::sleep(Duration::from_millis(5));
        }

        unsafe {
            let _ = audio_client.Stop();
        }
        MicSessionOutcome::Stopped
    }

    /// Medidor leve sob demanda via `IAudioMeterInformation` (eCapture padrão) em thread MTA dedicada.
    /// Aberto somente durante o teste de volume em Configurações quando não há gravação ativa.
    pub struct OnDemandMicMeter {
        stop_flag: Arc<AtomicBool>,
        peak_bits: Arc<AtomicU32>,
        meta: Arc<Mutex<(Option<String>, Option<String>)>>,
        join: Option<JoinHandle<()>>,
    }

    impl Default for OnDemandMicMeter {
        fn default() -> Self {
            Self::new()
        }
    }

    impl OnDemandMicMeter {
        pub fn new() -> Self {
            Self {
                stop_flag: Arc::new(AtomicBool::new(true)),
                peak_bits: Arc::new(AtomicU32::new(0.0f32.to_bits())),
                meta: Arc::new(Mutex::new((None, None))),
                join: None,
            }
        }

        pub fn is_running(&self) -> bool {
            self.join.is_some()
        }

        pub fn ensure_started(&mut self) {
            if self.join.is_some() {
                return;
            }
            self.stop_flag.store(false, Ordering::Release);
            self.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            if let Ok(mut g) = self.meta.lock() {
                *g = (None, None);
            }
            let stop_flag = Arc::clone(&self.stop_flag);
            let peak_bits = Arc::clone(&self.peak_bits);
            let meta = Arc::clone(&self.meta);
            self.join = thread::Builder::new()
                .name("izanagi-mic-meter".to_string())
                .spawn(move || run_mic_meter_worker(stop_flag, peak_bits, meta))
                .ok();
        }

        pub fn sample(&self) -> MicMeterSample {
            let peak = f32::from_bits(self.peak_bits.load(Ordering::Relaxed));
            let (device_name, error) = self
                .meta
                .lock()
                .map(|g| g.clone())
                .unwrap_or((None, None));
            MicMeterSample {
                peak_linear: peak,
                device_name,
                error,
            }
        }

        pub fn stop(&mut self) {
            self.stop_flag.store(true, Ordering::Release);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
            self.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            if let Ok(mut g) = self.meta.lock() {
                *g = (None, None);
            }
        }
    }

    impl Drop for OnDemandMicMeter {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn run_mic_meter_worker(
        stop_flag: Arc<AtomicBool>,
        peak_bits: Arc<AtomicU32>,
        meta: Arc<Mutex<(Option<String>, Option<String>)>>,
    ) {
        let _com = ComMtaScope::enter();
        let mut logged_once = false;

        let enumerator: IMMDeviceEnumerator =
            match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                Ok(e) => e,
                Err(err) => {
                    let msg = format!(
                        "Falha ao inicializar enumerador de microfone (HRESULT=0x{:08X})",
                        err.code().0 as u32
                    );
                    crate::logging::log(format!("Teste de microfone: {msg}"));
                    if let Ok(mut g) = meta.lock() {
                        *g = (None, Some(msg));
                    }
                    return;
                }
            };

        while !stop_flag.load(Ordering::Acquire) {
            let device_res = unsafe {
                enumerator
                    .GetDefaultAudioEndpoint(eCapture, eConsole)
                    .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications))
            };
            let device = match device_res {
                Ok(d) => d,
                Err(err) => {
                    let msg = if err.code() == E_ACCESSDENIED {
                        format!(
                            "Permissão de microfone negada pelo Windows (HRESULT=0x{:08X})",
                            err.code().0 as u32
                        )
                    } else if err.code() == HR_ERROR_NOT_FOUND {
                        "Nenhum microfone padrão ativo encontrado".to_string()
                    } else {
                        format!(
                            "Falha ao abrir microfone padrão (HRESULT=0x{:08X})",
                            err.code().0 as u32
                        )
                    };
                    if !logged_once {
                        crate::logging::log(format!("Teste de microfone: {msg}"));
                        logged_once = true;
                    }
                    if let Ok(mut g) = meta.lock() {
                        *g = (None, Some(msg));
                    }
                    peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            };

            let friendly_name = read_device_friendly_name(&device)
                .unwrap_or_else(|| "Microfone padrão".to_string());
            let meter: IAudioMeterInformation = match unsafe { device.Activate(CLSCTX_ALL, None) } {
                Ok(m) => m,
                Err(err) => {
                    let msg = format!(
                        "IAudioMeterInformation indisponível para '{friendly_name}' (HRESULT=0x{:08X})",
                        err.code().0 as u32
                    );
                    if !logged_once {
                        crate::logging::log(format!("Teste de microfone: {msg}"));
                        logged_once = true;
                    }
                    if let Ok(mut g) = meta.lock() {
                        *g = (Some(friendly_name), Some(msg));
                    }
                    peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            };

            // No Windows, `IAudioMeterInformation::GetPeakValue()` em endpoints `eCapture`
            // retorna 0.0 quando não há nenhum stream `IAudioClient` ativo no microfone.
            // Abrimos um cliente compartilhado leve apenas enquanto o teste estiver ativo
            // e o encerramos imediatamente ao sair/parar o teste.
            let audio_client: IAudioClient = match unsafe { device.Activate(CLSCTX_ALL, None) } {
                Ok(c) => c,
                Err(err) => {
                    let msg = if err.code() == E_ACCESSDENIED {
                        format!(
                            "Permissão de microfone negada pelo Windows (HRESULT=0x{:08X})",
                            err.code().0 as u32
                        )
                    } else {
                        format!(
                            "Falha ao ativar IAudioClient para '{friendly_name}' (HRESULT=0x{:08X})",
                            err.code().0 as u32
                        )
                    };
                    if !logged_once {
                        crate::logging::log(format!("Teste de microfone: {msg}"));
                        logged_once = true;
                    }
                    if let Ok(mut g) = meta.lock() {
                        *g = (Some(friendly_name), Some(msg));
                    }
                    peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            };
            let mix_ptr = match unsafe { audio_client.GetMixFormat() } {
                Ok(p) => p,
                Err(err) => {
                    let msg = format!(
                        "GetMixFormat falhou para '{friendly_name}' (HRESULT=0x{:08X})",
                        err.code().0 as u32
                    );
                    if !logged_once {
                        crate::logging::log(format!("Teste de microfone: {msg}"));
                        logged_once = true;
                    }
                    if let Ok(mut g) = meta.lock() {
                        *g = (Some(friendly_name), Some(msg));
                    }
                    peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(250));
                    continue;
                }
            };
            let init_res = unsafe {
                audio_client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 200_000, 0, mix_ptr, None)
            };
            unsafe {
                CoTaskMemFree(Some(mix_ptr.cast::<c_void>()));
            }
            if let Err(err) = init_res.and_then(|()| unsafe { audio_client.Start() }) {
                let msg = if err.code() == E_ACCESSDENIED {
                    format!(
                        "Permissão de microfone negada pelo Windows (HRESULT=0x{:08X})",
                        err.code().0 as u32
                    )
                } else {
                    format!(
                        "Falha ao iniciar stream leve de teste em '{friendly_name}' (HRESULT=0x{:08X})",
                        err.code().0 as u32
                    )
                };
                if !logged_once {
                    crate::logging::log(format!("Teste de microfone: {msg}"));
                    logged_once = true;
                }
                if let Ok(mut g) = meta.lock() {
                    *g = (Some(friendly_name), Some(msg));
                }
                peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                thread::sleep(Duration::from_millis(250));
                continue;
            }

            if !logged_once {
                crate::logging::log(format!(
                    "Teste de microfone aberto via IAudioMeterInformation: {friendly_name}"
                ));
                logged_once = true;
            }
            if let Ok(mut g) = meta.lock() {
                *g = (Some(friendly_name.clone()), None);
            }

            let active_id = read_device_id(&device);
            let mut last_default_check = Instant::now();

            while !stop_flag.load(Ordering::Acquire) {
                if last_default_check.elapsed() >= DEFAULT_DEVICE_POLL_INTERVAL {
                    last_default_check = Instant::now();
                    if let Some(cur) = query_default_capture_id(&enumerator) {
                        if !cur.is_empty() && cur != active_id {
                            break;
                        }
                    }
                }
                match unsafe { meter.GetPeakValue() } {
                    Ok(peak) => {
                        let safe = if peak.is_finite() && peak >= 0.0 {
                            peak
                        } else {
                            0.0
                        };
                        peak_bits.store(safe.to_bits(), Ordering::Relaxed);
                    }
                    Err(err) => {
                        let msg = format!(
                            "Leitura de pico do microfone interrompida (HRESULT=0x{:08X})",
                            err.code().0 as u32
                        );
                        if let Ok(mut g) = meta.lock() {
                            *g = (Some(friendly_name.clone()), Some(msg));
                        }
                        peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(35));
            }

            unsafe {
                let _ = audio_client.Stop();
            }
        }
    }
}
