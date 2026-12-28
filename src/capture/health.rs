use crate::capture::types::{
    CapturePauseTrigger, WindowDisplayAffinityKind, WINDOW_UNAVAILABLE_DIAGNOSTIC,
};
use crate::daemon::actor::{DaemonEvent, MediaFaultKind};

/// Tolerância padrão de janela congelada sem `FrameArrived` (dentro da faixa 15–30 s da spec).
pub const DEFAULT_HUNG_TOLERANCE_MS: u64 = 20_000;
/// Tolerância mínima aceita para pausa por janela congelada (15 s).
pub const MIN_HUNG_TOLERANCE_MS: u64 = 15_000;
/// Tolerância máxima aceita para pausa por janela congelada (30 s).
pub const MAX_HUNG_TOLERANCE_MS: u64 = 30_000;
/// Número de quadros iniciais consecutivos 100% zerados necessários para diagnosticar bloqueio silencioso.
pub const DEFAULT_INITIAL_ZERO_FRAME_LIMIT: u32 = 5;

/// Instantâneo de saúde Win32 de uma janela capturada, consultado na reconciliação de 1 s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowHealthSnapshot {
    pub window_valid: bool,
    pub is_hung: bool,
    pub display_affinity: WindowDisplayAffinityKind,
}

impl WindowHealthSnapshot {
    pub const fn healthy() -> Self {
        Self {
            window_valid: true,
            is_hung: false,
            display_affinity: WindowDisplayAffinityKind::None,
        }
    }
}

/// Abstração para consulta Win32 de saúde da janela (`IsWindow`, `IsHungAppWindow`, `GetWindowDisplayAffinity`).
pub trait WindowHealthProbe {
    fn probe_window(&self, hwnd: u64) -> WindowHealthSnapshot;
}

/// Implementação Win32 real da sonda de saúde da janela.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32WindowHealthProbe;

impl WindowHealthProbe for Win32WindowHealthProbe {
    fn probe_window(&self, hwnd: u64) -> WindowHealthSnapshot {
        #[cfg(windows)]
        {
            use std::ffi::c_void;
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                GetWindowDisplayAffinity, IsHungAppWindow, IsWindow,
            };

            if hwnd == 0 {
                return WindowHealthSnapshot {
                    window_valid: false,
                    is_hung: false,
                    display_affinity: WindowDisplayAffinityKind::None,
                };
            }

            let native = HWND(hwnd as *mut c_void);
            let valid = unsafe { IsWindow(native).as_bool() };
            if !valid {
                return WindowHealthSnapshot {
                    window_valid: false,
                    is_hung: false,
                    display_affinity: WindowDisplayAffinityKind::None,
                };
            }

            let is_hung = unsafe { IsHungAppWindow(native).as_bool() };
            let mut raw_affinity: u32 = 0;
            let display_affinity = match unsafe { GetWindowDisplayAffinity(native, &mut raw_affinity) }
            {
                Ok(()) => WindowDisplayAffinityKind::from_raw(raw_affinity),
                Err(_) => WindowDisplayAffinityKind::None,
            };

            WindowHealthSnapshot {
                window_valid: true,
                is_hung,
                display_affinity,
            }
        }

        #[cfg(not(windows))]
        {
            WindowHealthSnapshot {
                window_valid: hwnd != 0,
                is_hung: false,
                display_affinity: WindowDisplayAffinityKind::None,
            }
        }
    }
}

/// Calcula uma grade esparsa determinística de pontos `(x, y)` dentro de `[0..width) x [0..height)`
/// para inspecionar quadros iniciais sem ler a textura inteira de volta para a CPU.
pub fn compute_sparse_sample_points(width: u32, height: u32, max_points: usize) -> Vec<(u32, u32)> {
    if width == 0 || height == 0 || max_points == 0 {
        return Vec::new();
    }

    // Grade 4x4 interior (16 pontos cobrindo centro e quadrantes, evitando bordas 1px).
    let cols = 4u32.min(width);
    let rows = 4u32.min(height);
    let mut points = Vec::with_capacity((cols * rows) as usize);

    for r in 0..rows {
        let y = ((u64::from(r) * 2 + 1) * u64::from(height) / (u64::from(rows) * 2))
            .min(u64::from(height - 1)) as u32;
        for c in 0..cols {
            let x = ((u64::from(c) * 2 + 1) * u64::from(width) / (u64::from(cols) * 2))
                .min(u64::from(width - 1)) as u32;
            let pt = (x, y);
            if !points.contains(&pt) {
                points.push(pt);
                if points.len() >= max_points {
                    return points;
                }
            }
        }
    }

    points
}

/// Retorna `true` se TODOS os bytes BGRA amostrados estiverem estritamente zerados (`0x00`).
///
/// Diferencia superfícies zeradas silenciosamente por DRM/anti-cheat (`B=0, G=0, R=0, A=0`)
/// de telas pretas opacas legítimas de carregamento de jogo (`B=0, G=0, R=0, A=255`).
pub fn is_bgra_sample_all_zero(bgra_bytes: &[u8]) -> bool {
    !bgra_bytes.is_empty() && bgra_bytes.iter().all(|&b| b == 0)
}

/// Detector de quadros iniciais 100% zerados (bloqueio silencioso por anti-cheat sem erro WinRT).
///
/// Assim que um único quadro inicial apresentar qualquer byte diferente de zero, o detector é
/// desarmado permanentemente para o trecho atual, zerando o custo de inspeção em regime contínuo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitialZeroFrameDetector {
    limit: u32,
    consecutive_zero_frames: u32,
    disarmed_non_zero_seen: bool,
    triggered: bool,
}

impl InitialZeroFrameDetector {
    pub fn new(limit: u32) -> Self {
        Self {
            limit: limit.max(1),
            consecutive_zero_frames: 0,
            disarmed_non_zero_seen: false,
            triggered: false,
        }
    }

    pub fn should_sample(&self) -> bool {
        !self.disarmed_non_zero_seen && !self.triggered
    }

    pub fn is_disarmed(&self) -> bool {
        self.disarmed_non_zero_seen
    }

    pub fn is_triggered(&self) -> bool {
        self.triggered
    }

    pub fn consecutive_zero_frames(&self) -> u32 {
        self.consecutive_zero_frames
    }

    /// Registra o resultado da amostragem esparsa de um quadro inicial.
    /// Retorna `Some(CapturePauseTrigger::SilentZeroFrames { .. })` no quadro que atingir o limite.
    pub fn observe_sample(&mut self, all_zero: bool) -> Option<CapturePauseTrigger> {
        if self.disarmed_non_zero_seen || self.triggered {
            return None;
        }
        if all_zero {
            self.consecutive_zero_frames = self.consecutive_zero_frames.saturating_add(1);
            if self.consecutive_zero_frames >= self.limit {
                self.triggered = true;
                return Some(CapturePauseTrigger::SilentZeroFrames {
                    consecutive_zero_frames: self.consecutive_zero_frames,
                });
            }
        } else {
            self.consecutive_zero_frames = 0;
            self.disarmed_non_zero_seen = true;
        }
        None
    }

    pub fn reset(&mut self) {
        self.consecutive_zero_frames = 0;
        self.disarmed_non_zero_seen = false;
        self.triggered = false;
    }
}

/// Ação emitida pelo monitor de saúde da captura para o ator do daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureHealthAction {
    /// Pausa automática em `Paused(A)` por jogo congelado (`IsHungAppWindow` + sem `FrameArrived`)
    /// preservando a sessão sem sobrescrever o buffer circular FIFO.
    PauseFrozenWindow { elapsed_ms: u64, tolerance_ms: u64 },
    /// Pausa com diagnóstico explícito `"Janela indisponível"` (afinidade ou quadros iniciais zerados).
    PauseWindowUnavailable {
        diagnostic: &'static str,
        trigger: CapturePauseTrigger,
    },
    /// Janela alvo não é mais válida / foi fechada.
    WindowClosed,
}

impl CaptureHealthAction {
    /// Converte a ação de saúde em evento canônico do `DaemonActor` (`Paused(A)` preservando sessão).
    pub fn to_daemon_event(self) -> DaemonEvent {
        match self {
            Self::PauseFrozenWindow { .. } | Self::WindowClosed => DaemonEvent::SourceLost,
            Self::PauseWindowUnavailable { .. } => DaemonEvent::MediaFault {
                kind: MediaFaultKind::ProtectedContent,
                media_config_changed: false,
            },
        }
    }

    pub fn diagnostic_message(self) -> Option<&'static str> {
        match self {
            Self::PauseWindowUnavailable { diagnostic, .. } => Some(diagnostic),
            Self::PauseFrozenWindow { .. } | Self::WindowClosed => None,
        }
    }
}

/// Monitor de saúde da captura WGC:
/// 1. Na reconciliação de 1 s, consulta `IsHungAppWindow(hwnd)` e pausa em `Paused(A)` após
///    tolerância configurada (15–30 s) sem `FrameArrived` com janela congelada.
/// 2. Consulta `GetWindowDisplayAffinity(hwnd)` e audita quadros iniciais 100% zerados para
///    disparar o diagnóstico `"Janela indisponível"`.
#[derive(Debug, Clone)]
pub struct CaptureHealthMonitor {
    hwnd: u64,
    hung_tolerance_ms: u64,
    last_frame_arrived_ms: i64,
    hung_since_ms: Option<i64>,
    paused_for_hung: bool,
    paused_for_unavailable: bool,
    zero_detector: InitialZeroFrameDetector,
    active_diagnostic: Option<&'static str>,
}

impl CaptureHealthMonitor {
    pub fn new(
        hwnd: u64,
        started_mono_ms: i64,
        hung_tolerance_ms: u64,
        initial_zero_frame_limit: u32,
    ) -> Self {
        Self {
            hwnd,
            hung_tolerance_ms: hung_tolerance_ms.clamp(MIN_HUNG_TOLERANCE_MS, MAX_HUNG_TOLERANCE_MS),
            last_frame_arrived_ms: started_mono_ms,
            hung_since_ms: None,
            paused_for_hung: false,
            paused_for_unavailable: false,
            zero_detector: InitialZeroFrameDetector::new(initial_zero_frame_limit),
            active_diagnostic: None,
        }
    }

    pub fn with_defaults(hwnd: u64, started_mono_ms: i64) -> Self {
        Self::new(
            hwnd,
            started_mono_ms,
            DEFAULT_HUNG_TOLERANCE_MS,
            DEFAULT_INITIAL_ZERO_FRAME_LIMIT,
        )
    }

    pub fn hwnd(&self) -> u64 {
        self.hwnd
    }

    pub fn hung_tolerance_ms(&self) -> u64 {
        self.hung_tolerance_ms
    }

    pub fn should_sample_initial_frame(&self) -> bool {
        self.zero_detector.should_sample()
    }

    pub fn active_diagnostic(&self) -> Option<&'static str> {
        self.active_diagnostic
    }

    pub fn is_paused_for_hung(&self) -> bool {
        self.paused_for_hung
    }

    pub fn is_paused_for_unavailable(&self) -> bool {
        self.paused_for_unavailable
    }

    /// Reativa o monitor após retomada da sessão (`Paused(A) -> Recording(A)`), podendo
    /// atualizar o `hwnd` caso o jogo tenha recriado sua janela.
    pub fn reset_for_resume(&mut self, hwnd: u64, now_mono_ms: i64) {
        self.hwnd = hwnd;
        self.last_frame_arrived_ms = now_mono_ms;
        self.hung_since_ms = None;
        self.paused_for_hung = false;
        self.paused_for_unavailable = false;
        self.active_diagnostic = None;
        self.zero_detector.reset();
    }

    /// Registra a chegada real de um `FrameArrived` da sessão WGC.
    /// Se `sample_all_zero` for `Some(bool)` (enquanto o detector inicial estiver armado),
    /// verifica bloqueio silencioso por quadros 100% zerados.
    pub fn on_frame_arrived(
        &mut self,
        now_mono_ms: i64,
        sample_all_zero: Option<bool>,
    ) -> Option<CaptureHealthAction> {
        self.last_frame_arrived_ms = now_mono_ms;
        self.hung_since_ms = None;
        self.paused_for_hung = false;

        if let Some(all_zero) = sample_all_zero {
            if let Some(trigger) = self.zero_detector.observe_sample(all_zero) {
                self.paused_for_unavailable = true;
                self.active_diagnostic = Some(WINDOW_UNAVAILABLE_DIAGNOSTIC);
                return Some(CaptureHealthAction::PauseWindowUnavailable {
                    diagnostic: WINDOW_UNAVAILABLE_DIAGNOSTIC,
                    trigger,
                });
            }
        }

        None
    }

    /// Executa a verificação periódica de reconciliação (1 s) sobre `IsHungAppWindow` e
    /// `GetWindowDisplayAffinity`.
    pub fn reconcile_1s(
        &mut self,
        now_mono_ms: i64,
        probe: &dyn WindowHealthProbe,
    ) -> Option<CaptureHealthAction> {
        let snap = probe.probe_window(self.hwnd);

        if !snap.window_valid {
            self.hung_since_ms = None;
            return Some(CaptureHealthAction::WindowClosed);
        }

        if snap.display_affinity.is_capture_blocked() {
            self.active_diagnostic = Some(WINDOW_UNAVAILABLE_DIAGNOSTIC);
            if !self.paused_for_unavailable {
                self.paused_for_unavailable = true;
                return Some(CaptureHealthAction::PauseWindowUnavailable {
                    diagnostic: WINDOW_UNAVAILABLE_DIAGNOSTIC,
                    trigger: CapturePauseTrigger::ProtectedDisplayAffinity {
                        affinity: snap.display_affinity,
                    },
                });
            }
            return None;
        }

        if snap.is_hung {
            let hung_since = *self.hung_since_ms.get_or_insert(now_mono_ms);
            let hung_elapsed_ms = now_mono_ms.saturating_sub(hung_since).max(0) as u64;
            let no_frame_ms = now_mono_ms
                .saturating_sub(self.last_frame_arrived_ms)
                .max(0) as u64;

            if !self.paused_for_hung
                && hung_elapsed_ms >= self.hung_tolerance_ms
                && no_frame_ms >= self.hung_tolerance_ms
            {
                self.paused_for_hung = true;
                return Some(CaptureHealthAction::PauseFrozenWindow {
                    elapsed_ms: no_frame_ms,
                    tolerance_ms: self.hung_tolerance_ms,
                });
            }
        } else {
            self.hung_since_ms = None;
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_sample_points_stay_within_bounds() {
        let pts = compute_sparse_sample_points(3440, 1440, 16);
        assert_eq!(pts.len(), 16);
        assert!(pts.iter().all(|&(x, y)| x < 3440 && y < 1440));

        let tiny = compute_sparse_sample_points(2, 2, 16);
        assert!(!tiny.is_empty());
        assert!(tiny.iter().all(|&(x, y)| x < 2 && y < 2));
        assert!(compute_sparse_sample_points(0, 1080, 16).is_empty());
    }

    #[test]
    fn bgra_zero_detector_distinguishes_zeroed_surface_from_opaque_black() {
        assert!(is_bgra_sample_all_zero(&[0u8; 64]));
        // Tela preta opaca legítima tem canal alfa = 255.
        let mut opaque_black = [0u8; 16];
        opaque_black[3] = 255;
        assert!(!is_bgra_sample_all_zero(&opaque_black));
        assert!(!is_bgra_sample_all_zero(&[]));
    }
}
