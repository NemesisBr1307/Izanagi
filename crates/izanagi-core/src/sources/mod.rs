use crate::audio::process_loopback::{AudioSourceKind, CapturedAudioEvent, ProcessKey};
use crate::encode::aac::EncodedAacPacket;
use crate::store::writer::ThumbnailPayload;

/// Evento emitido por uma fonte de vídeo (nativa WGC+H.264 ou simulada em testes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoSourceEvent {
    /// Pacote H.264 em formato Annex B pronto para montagem fMP4 (`VideoFragmentAssembler`).
    EncodedPacket {
        pts_90k: u64,
        utc_ms: i64,
        annex_b: Vec<u8>,
        is_idr: bool,
    },
    /// Miniatura JPEG pronta emitida pela fonte de vídeo.
    ThumbnailReady(ThumbnailPayload),
    /// Janela capturada foi fechada.
    WindowClosed,
    /// Janela ficou indisponível/protegida.
    WindowUnavailable { diagnostic: String },
    /// Erro de pipeline da fonte de vídeo.
    Error(String),
}

/// Contrato interno mínimo de fonte de vídeo para desacoplar captura nativa (WGC) de testes simulados.
pub trait VideoFrameSource: Send {
    fn dimensions(&self) -> (u32, u32);
    fn poll_events(&mut self) -> Vec<VideoSourceEvent>;
    fn stop(&mut self);
}

/// Evento emitido por uma fonte de áudio (nativa WASAPI+AAC ou simulada em testes).
#[derive(Debug, Clone)]
pub enum AudioFeedEvent {
    /// Lote já codificado nas 4 trilhas AAC-LC (jogo, Discord, microfone, mixagem).
    EncodedBatch {
        tracks: [Vec<EncodedAacPacket>; 4],
        source_mask: u8,
    },
    /// Evento PCM capturado via Application Loopback por processo (para alimentação do mixer).
    ProcessAudio {
        source: AudioSourceKind,
        key: ProcessKey,
        event: CapturedAudioEvent,
    },
    /// Evento PCM capturado do microfone.
    MicrophoneAudio(CapturedAudioEvent),
    /// Erro de captura/codificação de áudio.
    Error(String),
}

/// Contrato interno mínimo de fonte de áudio para desacoplar captura nativa (WASAPI) de testes simulados.
pub trait AudioFeedSource: Send {
    fn audio_specific_config(&self) -> Vec<u8>;
    fn source_mask(&self) -> u8;
    fn poll_events(&mut self) -> Vec<AudioFeedEvent>;
    fn stop(&mut self);
}

/// Ponto de montagem das fontes nativas Windows (WGC + WASAPI + MF).
#[cfg(windows)]
pub mod native {
    use crate::audio::microphone::{ActiveMicTelemetry, MicrophoneCapturer, MicrophoneConfig};
    use crate::audio::process_loopback::{AudioSourceKind, ProcessLoopbackPool};
    use crate::capture::{CaptureError, WgcCaptureConfig, WgcWindowCapturer};
    use std::sync::Arc;

    /// Descritor de montagem nativa WGC/WASAPI para uma janela de jogo no Windows.
    pub struct NativeCaptureAssembly {
        pub wgc: WgcWindowCapturer,
        pub game_loopback: ProcessLoopbackPool,
        pub discord_loopback: ProcessLoopbackPool,
        pub microphone: MicrophoneCapturer,
    }

    impl NativeCaptureAssembly {
        pub fn start(
            wgc_config: WgcCaptureConfig,
            mic_config: MicrophoneConfig,
            mic_telemetry: Option<Arc<ActiveMicTelemetry>>,
        ) -> Result<Self, CaptureError> {
            let wgc = WgcWindowCapturer::start(wgc_config)?;
            let game_loopback = ProcessLoopbackPool::new(AudioSourceKind::Game);
            let discord_loopback = ProcessLoopbackPool::new(AudioSourceKind::Discord);
            let microphone =
                MicrophoneCapturer::start_with_telemetry(mic_config, mic_telemetry);
            Ok(Self {
                wgc,
                game_loopback,
                discord_loopback,
                microphone,
            })
        }

        pub fn stop(&mut self) {
            self.wgc.stop();
        }
    }
}
