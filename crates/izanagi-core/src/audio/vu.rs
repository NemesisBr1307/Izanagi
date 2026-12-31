/// Limite inferior da escala do VU meter (abaixo disso é exibido "Silêncio").
pub const VU_MIN_DBFS: f32 = -60.0;
/// Início da faixa amarela (-6 dBFS).
pub const VU_YELLOW_THRESHOLD_DBFS: f32 = -6.0;
/// Início da faixa vermelha / alerta de clipagem (-1 dBFS).
pub const VU_CLIP_THRESHOLD_DBFS: f32 = -1.0;
/// Tempo de retenção do marcador de pico antes de começar a decair (ms).
pub const VU_PEAK_HOLD_MS: u64 = 750;
/// Velocidade de queda suave do marcador de pico após a retenção (dB/s).
pub const VU_PEAK_DECAY_DB_PER_SEC: f32 = 24.0;
/// Tempo de retenção visual do badge `CLIP!` após um pico vermelho (ms).
pub const VU_CLIP_HOLD_MS: u64 = 900;

/// Faixa visual do medidor VU em dBFS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VuBand {
    Silence,
    Green,
    Yellow,
    Red,
}

#[cfg(any(windows, test))]
#[derive(Default)]
pub(super) struct Levels {
    pub peak: f32,
    energy: f64,
    count: usize,
}
#[cfg(any(windows, test))]
impl Levels {
    pub fn apply_gain(&mut self, frames: &mut [[f32; 2]], gain: f32) {
        for s in frames.iter_mut().flatten() {
            *s = if s.is_finite() {
                *s * gain.clamp(0., 2.)
            } else {
                0.
            };
            self.peak = self.peak.max(s.abs());
            self.energy += f64::from(*s).powi(2);
            self.count += 1;
        }
    }
    pub fn rms(&self) -> f32 {
        (self.energy / self.count.max(1) as f64).sqrt() as f32
    }
}

#[test]
fn mono_post_gain_levels_and_soft_limit() {
    use super::process_loopback::*;
    let fmt = PcmFormat {
        channels: 1,
        block_align: 4,
        ..PcmFormat::stereo_f32_48k()
    };
    let mut frames = Vec::new();
    decode_pcm_packet_to_stereo_f32(&0.25f32.to_le_bytes(), 1, &fmt, &mut frames);
    let mut levels = Levels::default();
    levels.apply_gain(&mut frames, 2.);
    assert_eq!(frames, [[0.5, 0.5]]);
    assert_eq!((levels.peak, levels.rms()), (0.5, 0.5));
    frames.push([1.5, -1.5]);
    super::mixer::PeakLimiter::default_48k().process_block_in_place(&mut frames);
    assert_eq!(frames[0], [0.5, 0.5]);
    assert!(frames[1][0] > 0.8 && frames[1][0] < 1.);
}

/// Aplica o ganho de rascunho (`mic_gain`) e o estado de mute (`mic_muted`) ao pico linear bruto.
pub fn apply_mic_gain_and_mute(raw_peak_linear: f32, mic_gain: f32, mic_muted: bool) -> f32 {
    if mic_muted || !raw_peak_linear.is_finite() || raw_peak_linear <= 0.0 {
        return 0.0;
    }
    let gain = if mic_gain.is_finite() && mic_gain > 0.0 {
        mic_gain
    } else {
        0.0
    };
    (raw_peak_linear * gain).max(0.0)
}

/// Converte amplitude linear de pico em dBFS (`20 * log10(linear)`).
/// Retorna `f32::NEG_INFINITY` quando `linear <= 0.0` ou não finito.
pub fn linear_to_dbfs(linear: f32) -> f32 {
    if !linear.is_finite() || linear <= 0.0 {
        return f32::NEG_INFINITY;
    }
    20.0 * linear.log10()
}

/// Classifica a faixa de cor do medidor VU conforme a referência:
/// - `< -60 dBFS`: Silêncio
/// - `-60 .. -6 dBFS`: Verde (zona saudável recomendada `-18 .. -6 dBFS`)
/// - `-6 .. -1 dBFS`: Amarelo
/// - `>= -1 dBFS`: Vermelho (`CLIP!`)
pub fn classify_vu_band(dbfs: f32) -> VuBand {
    if !dbfs.is_finite() || dbfs < VU_MIN_DBFS {
        VuBand::Silence
    } else if dbfs >= VU_CLIP_THRESHOLD_DBFS {
        VuBand::Red
    } else if dbfs >= VU_YELLOW_THRESHOLD_DBFS {
        VuBand::Yellow
    } else {
        VuBand::Green
    }
}

/// Normaliza um valor em dBFS para `[0.0, 1.0]` na escala `[-60 dBFS, 0 dBFS]`.
pub fn dbfs_to_normalized(dbfs: f32) -> f32 {
    if !dbfs.is_finite() || dbfs <= VU_MIN_DBFS {
        return 0.0;
    }
    ((dbfs - VU_MIN_DBFS) / -VU_MIN_DBFS).clamp(0.0, 1.0)
}

/// Formata leitura numérica (`"Silêncio"` abaixo de `-60 dBFS` ou `"-12.4 dBFS"`).
pub fn format_dbfs_readout(dbfs: f32) -> String {
    if !dbfs.is_finite() || dbfs < VU_MIN_DBFS {
        "Silêncio".to_string()
    } else {
        let clamped = dbfs.min(0.0);
        format!("{clamped:.1} dBFS")
    }
}

/// Estado puro e determinístico do medidor VU com peak-hold, decaimento suave e retenção de `CLIP!`.
#[derive(Debug, Clone, PartialEq)]
pub struct MicVuMeterState {
    pub current_dbfs: f32,
    pub peak_hold_dbfs: f32,
    peak_hold_elapsed_ms: u64,
    clip_hold_remaining_ms: u64,
}

impl Default for MicVuMeterState {
    fn default() -> Self {
        Self::new()
    }
}

impl MicVuMeterState {
    pub fn new() -> Self {
        Self {
            current_dbfs: f32::NEG_INFINITY,
            peak_hold_dbfs: f32::NEG_INFINITY,
            peak_hold_elapsed_ms: 0,
            clip_hold_remaining_ms: 0,
        }
    }

    pub fn reset(&mut self) {
        self.current_dbfs = f32::NEG_INFINITY;
        self.peak_hold_dbfs = f32::NEG_INFINITY;
        self.peak_hold_elapsed_ms = 0;
        self.clip_hold_remaining_ms = 0;
    }

    /// Atualiza o VU meter com o pico linear bruto capturado do endpoint, aplicando
    /// `mic_gain` e `mic_muted` do rascunho em tempo real e avançando `dt_ms`.
    pub fn update(&mut self, raw_peak_linear: f32, mic_gain: f32, mic_muted: bool, dt_ms: u64) {
        let effective = apply_mic_gain_and_mute(raw_peak_linear, mic_gain, mic_muted);
        let next_dbfs = linear_to_dbfs(effective);
        self.current_dbfs = next_dbfs;

        // Atualiza marcador de peak-hold com retenção curta e decaimento suave.
        if next_dbfs.is_finite() && next_dbfs >= VU_MIN_DBFS {
            if !self.peak_hold_dbfs.is_finite() || next_dbfs >= self.peak_hold_dbfs {
                self.peak_hold_dbfs = next_dbfs;
                self.peak_hold_elapsed_ms = 0;
            } else {
                self.decay_peak_hold(dt_ms, next_dbfs);
            }
        } else {
            self.decay_peak_hold(dt_ms, f32::NEG_INFINITY);
        }

        // Retenção breve do indicador `CLIP!` quando ultrapassa -1 dBFS.
        if classify_vu_band(next_dbfs) == VuBand::Red {
            self.clip_hold_remaining_ms = VU_CLIP_HOLD_MS;
        } else {
            self.clip_hold_remaining_ms = self.clip_hold_remaining_ms.saturating_sub(dt_ms);
        }
    }

    fn decay_peak_hold(&mut self, dt_ms: u64, floor_dbfs: f32) {
        if !self.peak_hold_dbfs.is_finite() {
            return;
        }
        self.peak_hold_elapsed_ms = self.peak_hold_elapsed_ms.saturating_add(dt_ms);
        if self.peak_hold_elapsed_ms > VU_PEAK_HOLD_MS {
            let decay_ms = dt_ms.min(self.peak_hold_elapsed_ms - VU_PEAK_HOLD_MS);
            let drop_db = (decay_ms as f32 / 1000.0) * VU_PEAK_DECAY_DB_PER_SEC;
            let decayed = self.peak_hold_dbfs - drop_db;
            if decayed < VU_MIN_DBFS {
                self.peak_hold_dbfs = floor_dbfs;
            } else {
                self.peak_hold_dbfs = decayed.max(floor_dbfs);
            }
        }
    }

    pub fn band(&self) -> VuBand {
        classify_vu_band(self.current_dbfs)
    }

    pub fn is_clipping(&self) -> bool {
        self.clip_hold_remaining_ms > 0 || classify_vu_band(self.current_dbfs) == VuBand::Red
    }

    pub fn normalized_level(&self) -> f32 {
        dbfs_to_normalized(self.current_dbfs)
    }

    pub fn normalized_peak_hold(&self) -> f32 {
        dbfs_to_normalized(self.peak_hold_dbfs)
    }

    pub fn readout(&self) -> String {
        format_dbfs_readout(self.current_dbfs)
    }
}
