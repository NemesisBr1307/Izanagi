use serde::{Deserialize, Serialize};
use std::fmt;

/// Retângulo de recorte com coordenadas e dimensões pares para pipelines YUV/NV12.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Calcula recorte centralizado 16:9 quando a janela/superfície excede proporção ultrawide,
/// garantindo alinhamento par para conversão NV12.
pub fn compute_ultrawide_16_9_crop(width: u32, height: u32) -> CropRect {
    let even_w = width & !1;
    let even_h = height & !1;
    if even_w == 0 || even_h == 0 {
        return CropRect {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    }

    // Verifica se largura/altura > 16/9 sem ponto flutuante.
    if u64::from(even_w) * 9 > u64::from(even_h) * 16 {
        let target_w = ((u64::from(even_h) * 16) / 9) as u32 & !1;
        let crop_w = target_w.min(even_w);
        let x = ((even_w - crop_w) / 2) & !1;
        CropRect {
            x,
            y: 0,
            width: crop_w,
            height: even_h,
        }
    } else {
        CropRect {
            x: 0,
            y: 0,
            width: even_w,
            height: even_h,
        }
    }
}

/// Nome legível do fabricante PCI a partir do Vendor ID DXGI.
pub fn vendor_name(vendor_id: u32) -> &'static str {
    match vendor_id {
        0x10DE => "NVIDIA",
        0x1002 | 0x1022 => "AMD",
        0x8086 => "Intel",
        0x1414 => "Microsoft",
        0x5143 => "Qualcomm",
        _ => "Unknown",
    }
}

/// Identificador LUID de um adaptador gráfico DXGI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GpuLuid {
    pub low_part: u32,
    pub high_part: i32,
}

/// Metadados de um adaptador GPU enumerado via DXGI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuAdapterInfo {
    pub index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub vendor_name: String,
    pub device_id: u32,
    pub luid: GpuLuid,
    pub dedicated_video_memory_bytes: u64,
    pub is_software: bool,
}

/// Tipo de fonte de captura suportado pelo MVP (restrito exclusivamente à janela).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSourceKind {
    Window,
}

/// Identificação forte de uma fonte de captura ativa.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSource {
    pub hwnd: u64,
    pub pid: u32,
    pub process_creation_time_100ns: u64,
    pub exe_key: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub kind: CaptureSourceKind,
}

/// Modo de execução de um codificador de vídeo H.264/AVC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderMode {
    Hardware,
    Software,
    Unavailable,
}

/// Descritor de um encoder H.264 encontrado via Media Foundation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEncoderInfo {
    pub name: String,
    pub mode: EncoderMode,
    pub codec: String,
}

/// Mensagem diagnóstica canônica exibida quando a janela bloqueia captura (DRM / anti-cheat / afinidade).
pub const WINDOW_UNAVAILABLE_DIAGNOSTIC: &str = "Janela indisponível";

/// Constantes brutas de `GetWindowDisplayAffinity` (Win32 `WinUser.h`).
pub const WDA_NONE_RAW: u32 = 0x0000_0000;
pub const WDA_MONITOR_RAW: u32 = 0x0000_0001;
pub const WDA_EXCLUDEFROMCAPTURE_RAW: u32 = 0x0000_0011;

/// Build mínima do Windows onde `GraphicsCaptureSession::SetIsBorderRequired(false)` existe.
/// Em builds consumer do Windows 10 (`< 20348`), a borda amarela do WGC é obrigatória.
pub const WINDOWS_10_YELLOW_BORDER_MIN_BUILD: u32 = 20_348;

/// Retorna `true` quando a versão do Windows impõe obrigatoriamente a borda amarela do WGC
/// (Windows 10 consumer builds `< 20348`, onde `SetIsBorderRequired(false)` não é suportado).
pub const fn is_wgc_yellow_border_mandatory(major: u32, build: u32) -> bool {
    major == 10 && build > 0 && build < WINDOWS_10_YELLOW_BORDER_MIN_BUILD
}

/// Classificação da afinidade de exibição de uma janela (`GetWindowDisplayAffinity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowDisplayAffinityKind {
    None,
    MonitorOnly,
    ExcludeFromCapture,
    Unknown(u32),
}

impl WindowDisplayAffinityKind {
    pub const fn from_raw(raw: u32) -> Self {
        match raw {
            WDA_NONE_RAW => Self::None,
            WDA_MONITOR_RAW => Self::MonitorOnly,
            WDA_EXCLUDEFROMCAPTURE_RAW => Self::ExcludeFromCapture,
            other => Self::Unknown(other),
        }
    }

    /// Qualquer afinidade diferente de `WDA_NONE` indica conteúdo protegido / captura bloqueada.
    pub const fn is_capture_blocked(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Causa detectada pelo subsistema de captura para pausar a sessão ativa sem sobrescrever o anel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CapturePauseTrigger {
    /// Janela congelada (`IsHungAppWindow == true`) e sem novos quadros `FrameArrived` além da tolerância.
    HungWindowTimeout { elapsed_ms: u64, tolerance_ms: u64 },
    /// Afinidade de exibição bloqueando captura (`WDA_MONITOR` ou `WDA_EXCLUDEFROMCAPTURE`).
    ProtectedDisplayAffinity { affinity: WindowDisplayAffinityKind },
    /// Anti-cheat / DWM retornando quadros iniciais 100% zerados silenciosamente sem erro WinRT.
    SilentZeroFrames { consecutive_zero_frames: u32 },
    /// Janela alvo fechada ou destruída durante a captura.
    WindowClosed,
}

impl CapturePauseTrigger {
    pub const fn diagnostic_message(self) -> Option<&'static str> {
        match self {
            Self::ProtectedDisplayAffinity { .. } | Self::SilentZeroFrames { .. } => {
                Some(WINDOW_UNAVAILABLE_DIAGNOSTIC)
            }
            Self::HungWindowTimeout { .. } | Self::WindowClosed => None,
        }
    }
}

/// Metadados de um quadro de vídeo capturado via WGC e convertido para NV12 em memória de vídeo (GPU).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedFrameMeta {
    pub frame_index: u64,
    pub system_relative_time_100ns: i64,
    pub source_texture_width: u32,
    pub source_texture_height: u32,
    pub content_width: u32,
    pub content_height: u32,
    pub crop_rect: CropRect,
    pub output_width: u32,
    pub output_height: u32,
    pub resized_since_prev: bool,
}

/// Estado real verificado em execução para um subsistema do sistema operacional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CapabilityProbeStatus {
    Available,
    Reduced { reason: String },
    Unavailable { reason: String },
}

/// Relatório de capacidades reais sondadas em tempo de execução.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub platform: String,
    pub windows_build_number: Option<u32>,
    pub wgc_window_capture: CapabilityProbeStatus,
    pub wgc_yellow_border_mandatory: bool,
    pub d3d11_video_processor: CapabilityProbeStatus,
    pub media_foundation: CapabilityProbeStatus,
    pub h264_hardware_encoders: Vec<VideoEncoderInfo>,
    pub h264_software_available: bool,
    pub aac_encoder_available: bool,
    pub aac_four_instances_verified: bool,
    pub process_audio_loopback: CapabilityProbeStatus,
    pub gpu_adapters: Vec<GpuAdapterInfo>,
    pub notes: Vec<String>,
}

/// Erros de captura e inicialização de subsistemas nativos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    UnsupportedPlatform,
    WgcUnavailable(String),
    ProtectedWindow(String),
    VideoProcessorError(String),
    MediaFoundationUnavailable(String),
    AudioLoopbackUnavailable(String),
    CryptoRngFailed(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                write!(f, "plataforma não suportada (requer Windows 10/11 x64)")
            }
            Self::WgcUnavailable(msg) => write!(f, "WGC indisponível: {msg}"),
            Self::ProtectedWindow(msg) => {
                write!(f, "{WINDOW_UNAVAILABLE_DIAGNOSTIC}: {msg}")
            }
            Self::VideoProcessorError(msg) => {
                write!(f, "falha no D3D11 Video Processor: {msg}")
            }
            Self::MediaFoundationUnavailable(msg) => {
                write!(f, "Media Foundation indisponível: {msg}")
            }
            Self::AudioLoopbackUnavailable(msg) => {
                write!(f, "Application Loopback indisponível: {msg}")
            }
            Self::CryptoRngFailed(msg) => write!(f, "falha no RNG criptográfico: {msg}"),
        }
    }
}

impl std::error::Error for CaptureError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ultrawide_16_9_crop_preserves_standard_aspect_and_centers_ultrawide() {
        assert_eq!(
            compute_ultrawide_16_9_crop(1920, 1080),
            CropRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }
        );

        assert_eq!(
            compute_ultrawide_16_9_crop(3440, 1440),
            CropRect {
                x: 440,
                y: 0,
                width: 2560,
                height: 1440,
            }
        );

        assert_eq!(
            compute_ultrawide_16_9_crop(5120, 1440),
            CropRect {
                x: 1280,
                y: 0,
                width: 2560,
                height: 1440,
            }
        );

        let odd = compute_ultrawide_16_9_crop(2561, 1081);
        assert_eq!(odd.x % 2, 0);
        assert_eq!(odd.width % 2, 0);
        assert_eq!(odd.height % 2, 0);
    }

    #[test]
    fn vendor_name_maps_known_ids() {
        assert_eq!(vendor_name(0x10DE), "NVIDIA");
        assert_eq!(vendor_name(0x1002), "AMD");
        assert_eq!(vendor_name(0x8086), "Intel");
        assert_eq!(vendor_name(0x1414), "Microsoft");
        assert_eq!(vendor_name(0xFFFF), "Unknown");
    }
}
