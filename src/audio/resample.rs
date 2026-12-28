use crate::daemon::clock::HNS_PER_SECOND;
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use std::collections::VecDeque;

/// Taxa interna fixa do mixer e dos 4 encoders AAC-LC (seção 6.3).
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;
/// Estéreo (2 canais) em toda a pipeline de áudio.
pub const AUDIO_CHANNELS: usize = 2;
/// Bloco fixo de saída do mixer: 10 ms a 48 kHz = 480 quadros estéreo.
pub const MIXER_BLOCK_FRAMES: usize = 480;
/// Alvo de ocupação da FIFO pós-resampler (50 ms = 2.400 quadros a 48 kHz).
pub const TARGET_OCCUPANCY_MS: f64 = 50.0;
pub const TARGET_OCCUPANCY_FRAMES: usize = 2_400;
/// Limite rígido de buffer por cliente (250 ms = 12.000 quadros a 48 kHz, seção 2.1).
pub const MAX_BUFFER_MS: u32 = 250;
pub const MAX_FIFO_FRAMES: usize = 12_000;

/// Janela móvel para estimativa da inclinação amostras/QPC (2 segundos em unidades de 100 ns).
pub const RATE_ESTIMATOR_WINDOW_100NS: i64 = 2 * HNS_PER_SECOND;
/// Período de atualização do controlador PI (500 ms = 50 blocos de 10 ms).
pub const PI_UPDATE_INTERVAL_MS: f64 = 500.0;
pub const PI_UPDATE_INTERVAL_FRAMES: usize = 24_000;
/// Ganhos padrão do controlador PI (seção 6.3).
pub const PI_KP_PPM_PER_MS: f64 = 2.0;
pub const PI_KI_PPM_PER_MS_S: f64 = 0.2;
/// Saturação máxima da correção de taxa (±300 ppm).
pub const MAX_CORRECTION_PPM: f64 = 300.0;
/// Limite de variação (slew rate) por atualização de 500 ms (±20 ppm com rampa).
pub const MAX_STEP_PPM_PER_UPDATE: f64 = 20.0;

/// Parâmetros leves do filtro sinc polinomial no `rubato` para comportar até 9 clientes estéreo
/// simultâneos (4 Jogo + 4 Discord + 1 Microfone) dentro do orçamento de CPU da Revisão 2.1.
pub const DEFAULT_SINC_LEN: usize = 64;
pub const DEFAULT_OVERSAMPLING_FACTOR: usize = 128;
pub const DEFAULT_F_CUTOFF: f32 = 0.92;

/// Tipo de interpolação polinomial leve usada no `rubato::SincFixedIn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResamplerInterpolation {
    Linear,
    Cubic,
}

impl ResamplerInterpolation {
    fn to_rubato(self) -> SincInterpolationType {
        match self {
            Self::Linear => SincInterpolationType::Linear,
            Self::Cubic => SincInterpolationType::Cubic,
        }
    }
}

/// Configuração do resampler adaptativo por cliente de áudio.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResamplerConfig {
    pub input_sample_rate: u32,
    pub output_sample_rate: u32,
    pub target_occupancy_ms: f64,
    pub max_buffer_ms: u32,
    pub sinc_len: usize,
    pub oversampling_factor: usize,
    pub f_cutoff: f32,
    pub interpolation: ResamplerInterpolation,
    pub kp_ppm_per_ms: f64,
    pub ki_ppm_per_ms_s: f64,
    pub max_correction_ppm: f64,
    pub max_step_ppm_per_update: f64,
}

impl ResamplerConfig {
    pub fn for_input_rate(input_sample_rate: u32) -> Self {
        Self {
            input_sample_rate: input_sample_rate.max(8_000),
            output_sample_rate: AUDIO_SAMPLE_RATE_HZ,
            target_occupancy_ms: TARGET_OCCUPANCY_MS,
            max_buffer_ms: MAX_BUFFER_MS,
            sinc_len: DEFAULT_SINC_LEN,
            oversampling_factor: DEFAULT_OVERSAMPLING_FACTOR,
            f_cutoff: DEFAULT_F_CUTOFF,
            interpolation: ResamplerInterpolation::Linear,
            kp_ppm_per_ms: PI_KP_PPM_PER_MS,
            ki_ppm_per_ms_s: PI_KI_PPM_PER_MS_S,
            max_correction_ppm: MAX_CORRECTION_PPM,
            max_step_ppm_per_update: MAX_STEP_PPM_PER_UPDATE,
        }
    }

    pub fn target_occupancy_frames(&self) -> usize {
        ((self.target_occupancy_ms * f64::from(self.output_sample_rate)) / 1_000.0).round() as usize
    }

    pub fn max_fifo_frames(&self) -> usize {
        ((u64::from(self.max_buffer_ms) * u64::from(self.output_sample_rate)) / 1_000) as usize
    }

    pub fn input_chunk_frames(&self) -> usize {
        // Bloco de ~10 ms na taxa de entrada (480 @ 48 kHz, 441 @ 44.1 kHz, 960 @ 96 kHz).
        ((u64::from(self.input_sample_rate) * 10 + 500) / 1_000).clamp(64, 4_096) as usize
    }
}

/// Flags de qualidade vindas de `IAudioCaptureClient::GetBuffer`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PacketTimingFlags {
    pub silent: bool,
    pub data_discontinuity: bool,
    pub timestamp_error: bool,
}

/// Estatísticas observáveis do resampler e controlador PI para telemetria e testes determinísticos.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ResamplerStats {
    pub input_frames_total: u64,
    pub output_frames_emitted: u64,
    pub blocks_pulled: u64,
    pub underrun_blocks: u64,
    pub underrun_frames: u64,
    pub overflow_dropped_frames: u64,
    pub silence_idle_blocks: u64,
    pub discontinuity_resets: u64,
    pub timestamp_freeze_events: u64,
    pub idle_freeze_events: u64,
    pub pi_updates_applied: u64,
    pub current_occupancy_frames: usize,
    pub current_occupancy_ms: f64,
    pub feedforward_ppm: f64,
    pub pi_integral_ms_s: f64,
    pub applied_correction_ppm: f64,
    pub is_idle: bool,
}

/// Resultado de um pull de 480 amostras (10 ms a 48 kHz).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullBlockOutcome {
    pub frames_written: usize,
    pub had_underrun: bool,
    pub filled_with_idle_silence: bool,
}

/// Controlador PI com estimador de taxa via inclinação QPC (janela móvel de 2 s), anti-windup
/// e congelamento/reset explícito em ociosidade de Process Loopback (`GetNextPacketSize == 0`).
#[derive(Debug, Clone)]
pub struct DriftPiController {
    nominal_input_rate: f64,
    target_occupancy_ms: f64,
    kp: f64,
    ki: f64,
    max_correction_ppm: f64,
    max_step_ppm: f64,
    /// Janela móvel de `(qpc_100ns, cumulative_input_frames)` ao longo dos últimos 2 s.
    slope_window: VecDeque<(i64, u64)>,
    feedforward_ppm: f64,
    filtered_error_ms: Option<f64>,
    integral_ms_s: f64,
    applied_correction_ppm: f64,
    timestamp_frozen: bool,
    is_idle: bool,
    pi_updates_applied: u64,
    idle_freeze_events: u64,
    timestamp_freeze_events: u64,
}

impl DriftPiController {
    pub fn new(cfg: &ResamplerConfig) -> Self {
        Self {
            nominal_input_rate: f64::from(cfg.input_sample_rate),
            target_occupancy_ms: cfg.target_occupancy_ms,
            kp: cfg.kp_ppm_per_ms,
            ki: cfg.ki_ppm_per_ms_s,
            max_correction_ppm: cfg.max_correction_ppm,
            max_step_ppm: cfg.max_step_ppm_per_update,
            slope_window: VecDeque::with_capacity(256),
            feedforward_ppm: 0.0,
            filtered_error_ms: None,
            integral_ms_s: 0.0,
            applied_correction_ppm: 0.0,
            timestamp_frozen: false,
            is_idle: false,
            pi_updates_applied: 0,
            idle_freeze_events: 0,
            timestamp_freeze_events: 0,
        }
    }

    pub fn applied_correction_ppm(&self) -> f64 {
        self.applied_correction_ppm
    }

    pub fn feedforward_ppm(&self) -> f64 {
        self.feedforward_ppm
    }

    pub fn integral_ms_s(&self) -> f64 {
        self.integral_ms_s
    }

    pub fn is_idle(&self) -> bool {
        self.is_idle
    }

    pub fn is_timestamp_frozen(&self) -> bool {
        self.timestamp_frozen
    }

    pub fn pi_updates_applied(&self) -> u64 {
        self.pi_updates_applied
    }

    pub fn idle_freeze_events(&self) -> u64 {
        self.idle_freeze_events
    }

    pub fn timestamp_freeze_events(&self) -> u64 {
        self.timestamp_freeze_events
    }

    /// Observa a chegada de um pacote com carimbo QPC (já em unidades de 100 ns) e contagem
    /// acumulada de quadros de entrada. Atualiza o estimador de inclinação em janela móvel de 2 s.
    pub fn observe_packet(
        &mut self,
        qpc_100ns: Option<i64>,
        cumulative_input_frames: u64,
        flags: PacketTimingFlags,
    ) {
        if flags.data_discontinuity {
            self.reset_on_discontinuity();
        }

        if flags.timestamp_error {
            self.timestamp_frozen = true;
            self.timestamp_freeze_events = self.timestamp_freeze_events.saturating_add(1);
            return;
        }

        self.timestamp_frozen = false;

        let Some(qpc) = qpc_100ns else {
            return;
        };

        if let Some(&(last_qpc, last_frames)) = self.slope_window.back() {
            // Rejeita regressões ou saltos anômalos (> 500 ms sem sinalização prévia).
            if qpc <= last_qpc || cumulative_input_frames < last_frames {
                self.timestamp_frozen = true;
                self.timestamp_freeze_events = self.timestamp_freeze_events.saturating_add(1);
                return;
            }
            if qpc - last_qpc > 5_000_000 {
                self.slope_window.clear();
            }
        }

        self.slope_window.push_back((qpc, cumulative_input_frames));
        while let Some(&(oldest_qpc, _)) = self.slope_window.front() {
            if qpc - oldest_qpc > RATE_ESTIMATOR_WINDOW_100NS && self.slope_window.len() > 2 {
                self.slope_window.pop_front();
            } else {
                break;
            }
        }

        if let (Some(&(t0, f0)), Some(&(t1, _))) =
            (self.slope_window.front(), self.slope_window.back())
        {
            let dt_100ns = t1 - t0;
            // Exige janela mínima de 0,5 s e ao menos 4 pontos para regressão linear (OLS)
            // resistente ao jitter de entrega de pacotes WASAPI.
            if dt_100ns >= 5_000_000 && self.slope_window.len() >= 4 {
                let n = self.slope_window.len() as f64;
                let mut sum_x = 0.0f64;
                let mut sum_y = 0.0f64;
                for &(ti, fi) in &self.slope_window {
                    sum_x += ((ti - t0) as f64) / (HNS_PER_SECOND as f64);
                    sum_y += (fi.saturating_sub(f0)) as f64;
                }
                let mean_x = sum_x / n;
                let mean_y = sum_y / n;

                let mut cov_xy = 0.0f64;
                let mut var_x = 0.0f64;
                for &(ti, fi) in &self.slope_window {
                    let dx = ((ti - t0) as f64) / (HNS_PER_SECOND as f64) - mean_x;
                    let dy = (fi.saturating_sub(f0)) as f64 - mean_y;
                    cov_xy += dx * dy;
                    var_x += dx * dx;
                }

                if var_x > 1e-6 {
                    let measured_rate = cov_xy / var_x;
                    if measured_rate > 1_000.0 && measured_rate.is_finite() {
                        // Se o relógio de entrada roda +150 ppm mais rápido (`measured > nominal`),
                        // precisamos REDUZIR a razão saída/entrada em -150 ppm.
                        let raw_ppm = ((self.nominal_input_rate / measured_rate) - 1.0) * 1_000_000.0;
                        // Descarta estimativas absurdas (> 5.000 ppm) típicas de retomada/glitch.
                        if raw_ppm.abs() <= 5_000.0 {
                            let clamped =
                                raw_ppm.clamp(-self.max_correction_ppm, self.max_correction_ppm);
                            self.feedforward_ppm = 0.25 * clamped + 0.75 * self.feedforward_ppm;
                        }
                    }
                }
            }
        }
    }

    /// Congela e reseta explicitamente o integrador PI quando o cliente Process Loopback entra em
    /// ociosidade (`GetNextPacketSize == 0` / ausência de pacotes), prevenindo windup até `+300 ppm`
    /// e a distorção de pitch de ~7,5 s na retomada do áudio (Revisão 2.1).
    pub fn notify_idle(&mut self) {
        if !self.is_idle {
            self.is_idle = true;
            self.idle_freeze_events = self.idle_freeze_events.saturating_add(1);
        }
        self.integral_ms_s = 0.0;
        self.filtered_error_ms = None;
        self.slope_window.clear();
        // Mantém a taxa neutra/estimada limpa (sem permitir deriva acumulada pela fila vazia).
        self.applied_correction_ppm = self
            .feedforward_ppm
            .clamp(-self.max_correction_ppm, self.max_correction_ppm);
    }

    /// Marca retorno de pacotes ativos após período ocioso, reancorando a janela de inclinação
    /// com integrador zerado.
    pub fn notify_active(&mut self) {
        if self.is_idle {
            self.is_idle = false;
            self.integral_ms_s = 0.0;
            self.filtered_error_ms = None;
            self.slope_window.clear();
        }
    }

    /// Reinicia estimador e integrador após `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY` ou troca de
    /// dispositivo.
    pub fn reset_on_discontinuity(&mut self) {
        self.slope_window.clear();
        self.filtered_error_ms = None;
        self.integral_ms_s = 0.0;
        self.feedforward_ppm = 0.0;
        self.applied_correction_ppm = 0.0;
        self.timestamp_frozen = false;
    }

    /// Executa uma atualização periódica (a cada 500 ms) do controlador PI sobre a ocupação da
    /// FIFO de 48 kHz pós-`SincFixedIn`. Retorna `Some(new_ppm)` quando a razão deve ser atualizada.
    pub fn update_pi(&mut self, occupancy_ms: f64, dt_secs: f64) -> Option<f64> {
        if self.is_idle || self.timestamp_frozen || dt_secs <= 0.0 || !occupancy_ms.is_finite() {
            return None;
        }

        // Erro positivo = fila acima de 50 ms -> precisa REDUZIR razão saída/entrada (ppm negativo).
        let raw_error_ms = occupancy_ms - self.target_occupancy_ms;
        let filtered = match self.filtered_error_ms {
            Some(prev) => 0.35 * raw_error_ms + 0.65 * prev,
            None => raw_error_ms,
        };
        self.filtered_error_ms = Some(filtered);

        let p_ppm = -self.kp * filtered;
        let candidate_integral = self.integral_ms_s + filtered * dt_secs;
        let candidate_total = self.feedforward_ppm + p_ppm - self.ki * candidate_integral;

        // Anti-windup por clamping condicional: só integra se não estiver saturado na mesma direção.
        let saturated_hi = candidate_total > self.max_correction_ppm && (-self.ki * filtered) > 0.0;
        let saturated_lo =
            candidate_total < -self.max_correction_ppm && (-self.ki * filtered) < 0.0;
        if !saturated_hi && !saturated_lo {
            let max_integral = if self.ki > 0.0 {
                self.max_correction_ppm / self.ki
            } else {
                0.0
            };
            self.integral_ms_s = candidate_integral.clamp(-max_integral, max_integral);
        }

        let desired_ppm = (self.feedforward_ppm + p_ppm - self.ki * self.integral_ms_s)
            .clamp(-self.max_correction_ppm, self.max_correction_ppm);

        // Limite de variação (slew rate) de ±20 ppm por atualização (aplicado com rampa no rubato).
        let step = (desired_ppm - self.applied_correction_ppm)
            .clamp(-self.max_step_ppm, self.max_step_ppm);
        self.applied_correction_ppm = (self.applied_correction_ppm + step)
            .clamp(-self.max_correction_ppm, self.max_correction_ppm);
        self.pi_updates_applied = self.pi_updates_applied.saturating_add(1);

        Some(self.applied_correction_ppm)
    }
}

/// Resampler adaptativo assíncrono por cliente WASAPI usando `rubato =0.16.2` (`SincFixedIn<f32>`),
/// com **FIFO de ocupação a 48 kHz posicionada APÓS o `SincFixedIn`** (alvo 50 ms / limite 250 ms)
/// para alimentar blocos fixos de 480 amostras ao mixer sem underruns de 1 amostra quando a fase
/// fracionária oscilar.
pub struct AdaptiveResampler {
    cfg: ResamplerConfig,
    resampler: SincFixedIn<f32>,
    in_chunk_frames: usize,
    /// Staging de entrada pré-alocado na taxa nativa do cliente até formar `in_chunk_frames`.
    in_staging_l: Vec<f32>,
    in_staging_r: Vec<f32>,
    /// Buffers não-intercalados pré-alocados para `process_into_buffer` (zero alocação no hot path).
    in_scratch: [Vec<f32>; AUDIO_CHANNELS],
    out_scratch: [Vec<f32>; AUDIO_CHANNELS],
    /// FIFO de ocupação em 48 kHz posicionada APÓS o `SincFixedIn` (alvo 50 ms = 2.400 quadros).
    out_fifo: VecDeque<[f32; AUDIO_CHANNELS]>,
    target_occupancy_frames: usize,
    max_fifo_frames: usize,
    controller: DriftPiController,
    /// Contador de quadros de saída consumidos desde a última atualização PI (500 ms = 24.000).
    frames_since_pi_update: usize,
    /// Quantidade de quadros recebidos na entrada desde a última janela PI (detecção de ociosidade).
    input_frames_in_window: u64,
    /// Quantidade consecutiva de pulls sem chegada de pacotes (para detecção automática de idle).
    silent_pulls_without_input: u32,
    stats: ResamplerStats,
}

impl AdaptiveResampler {
    /// Cria um novo resampler adaptativo com buffers pré-alocados e FIFO de saída pré-carregada
    /// no alvo de 50 ms (2.400 quadros a 48 kHz) para absorver deriva e variação de fase sem underrun.
    pub fn new(cfg: ResamplerConfig) -> Result<Self, String> {
        let base_ratio = f64::from(cfg.output_sample_rate) / f64::from(cfg.input_sample_rate);
        let in_chunk_frames = cfg.input_chunk_frames();
        let params = SincInterpolationParameters {
            sinc_len: cfg.sinc_len.clamp(16, 256),
            f_cutoff: cfg.f_cutoff.clamp(0.5, 0.99),
            oversampling_factor: cfg.oversampling_factor.clamp(16, 512),
            interpolation: cfg.interpolation.to_rubato(),
            window: WindowFunction::BlackmanHarris2,
        };

        // Margem relativa confortável (±5%) acima do clamp de ±300 ppm para evitar RatioOutOfBounds.
        let resampler = SincFixedIn::<f32>::new(
            base_ratio,
            1.05,
            params,
            in_chunk_frames,
            AUDIO_CHANNELS,
        )
        .map_err(|e| format!("falha ao construir SincFixedIn: {e}"))?;

        let out_max = resampler.output_frames_max().max(in_chunk_frames + 32);
        let target_occupancy_frames = cfg.target_occupancy_frames();
        let max_fifo_frames = cfg
            .max_fifo_frames()
            .max(target_occupancy_frames + MIXER_BLOCK_FRAMES * 2);

        let mut out_fifo = VecDeque::with_capacity(max_fifo_frames + MIXER_BLOCK_FRAMES);
        // Pré-carrega a FIFO pós-resampler no alvo de 50 ms (silêncio inicial alinhado ao target).
        for _ in 0..target_occupancy_frames {
            out_fifo.push_back([0.0f32; AUDIO_CHANNELS]);
        }

        let controller = DriftPiController::new(&cfg);
        let mut stats = ResamplerStats::default();
        stats.current_occupancy_frames = out_fifo.len();
        stats.current_occupancy_ms =
            (out_fifo.len() as f64 * 1_000.0) / f64::from(cfg.output_sample_rate);

        Ok(Self {
            cfg,
            resampler,
            in_chunk_frames,
            in_staging_l: Vec::with_capacity(in_chunk_frames * 4),
            in_staging_r: Vec::with_capacity(in_chunk_frames * 4),
            in_scratch: [
                vec![0.0f32; in_chunk_frames],
                vec![0.0f32; in_chunk_frames],
            ],
            out_scratch: [vec![0.0f32; out_max], vec![0.0f32; out_max]],
            out_fifo,
            target_occupancy_frames,
            max_fifo_frames,
            controller,
            frames_since_pi_update: 0,
            input_frames_in_window: 0,
            silent_pulls_without_input: 0,
            stats,
        })
    }

    pub fn config(&self) -> ResamplerConfig {
        self.cfg
    }

    /// Atraso interno de grupo do filtro sinc do `rubato` em quadros de saída a 48 kHz.
    pub fn output_delay_frames(&self) -> usize {
        self.resampler.output_delay()
    }

    /// Atraso nominal total do cliente em quadros de 48 kHz (`output_delay() + alvo FIFO 50 ms`).
    pub fn total_nominal_delay_frames(&self) -> usize {
        self.resampler
            .output_delay()
            .saturating_add(self.target_occupancy_frames)
    }

    pub fn occupancy_frames(&self) -> usize {
        self.out_fifo.len()
    }

    pub fn occupancy_ms(&self) -> f64 {
        (self.out_fifo.len() as f64 * 1_000.0) / f64::from(self.cfg.output_sample_rate)
    }

    /// Ocupação total efetiva em milissegundos a 48 kHz (`out_fifo` + quadros pendentes no staging
    /// de entrada convertidos pela razão nominal), eliminando o viés dente-de-serra de 0..10 ms do
    /// enquadramento de entrada no controlador PI.
    pub fn effective_occupancy_ms(&self) -> f64 {
        let base_ratio =
            f64::from(self.cfg.output_sample_rate) / f64::from(self.cfg.input_sample_rate);
        let total_48k_frames =
            (self.out_fifo.len() as f64) + (self.in_staging_l.len() as f64) * base_ratio;
        (total_48k_frames * 1_000.0) / f64::from(self.cfg.output_sample_rate)
    }

    pub fn controller(&self) -> &DriftPiController {
        &self.controller
    }

    pub fn stats(&self) -> ResamplerStats {
        let mut s = self.stats;
        s.current_occupancy_frames = self.out_fifo.len();
        s.current_occupancy_ms = self.occupancy_ms();
        s.feedforward_ppm = self.controller.feedforward_ppm();
        s.pi_integral_ms_s = self.controller.integral_ms_s();
        s.applied_correction_ppm = self.controller.applied_correction_ppm();
        s.is_idle = self.controller.is_idle();
        s.pi_updates_applied = self.controller.pi_updates_applied();
        s.idle_freeze_events = self.controller.idle_freeze_events();
        s.timestamp_freeze_events = self.controller.timestamp_freeze_events();
        s
    }

    /// Sinaliza que o cliente `Process Loopback` está ocioso (`GetNextPacketSize == 0` / ausência
    /// de áudio do processo), congelando e resetando o integrador PI para evitar windup até +300 ppm.
    pub fn notify_idle(&mut self) {
        self.controller.notify_idle();
        let rel = 1.0 + self.controller.applied_correction_ppm() * 1e-6;
        let _ = self.resampler.set_resample_ratio_relative(rel, true);
    }

    /// Reseta completamente estado do resampler, staging e FIFO após descontinuidade ou troca de
    /// geração/dispositivo, re-primando a FIFO em 50 ms de silêncio.
    pub fn reset(&mut self) {
        self.resampler.reset();
        self.in_staging_l.clear();
        self.in_staging_r.clear();
        self.out_fifo.clear();
        for _ in 0..self.target_occupancy_frames {
            self.out_fifo.push_back([0.0f32; AUDIO_CHANNELS]);
        }
        self.controller.reset_on_discontinuity();
        self.frames_since_pi_update = 0;
        self.input_frames_in_window = 0;
        self.silent_pulls_without_input = 0;
        self.stats.discontinuity_resets = self.stats.discontinuity_resets.saturating_add(1);
    }

    /// Empilha um pacote estéreo f32 recebido do WASAPI (ou gerador sintético) com carimbo QPC
    /// em unidades de 100 ns e flags de qualidade.
    pub fn push_stereo_packet(
        &mut self,
        stereo_frames: &[[f32; AUDIO_CHANNELS]],
        qpc_100ns: Option<i64>,
        flags: PacketTimingFlags,
    ) -> Result<(), String> {
        if flags.data_discontinuity {
            self.reset();
        }

        if stereo_frames.is_empty() {
            return Ok(());
        }

        // Se o cliente estava ocioso e o áudio voltou, reativa o controlador limpo e re-prima a
        // FIFO pós-resampler até o alvo de 50 ms caso tenha esvaziado durante o silêncio ocioso.
        if self.controller.is_idle() {
            self.controller.notify_active();
            if self.out_fifo.len() < self.target_occupancy_frames {
                let pad = self.target_occupancy_frames - self.out_fifo.len();
                for _ in 0..pad {
                    self.out_fifo.push_back([0.0f32; AUDIO_CHANNELS]);
                }
            }
            self.frames_since_pi_update = 0;
        }

        self.silent_pulls_without_input = 0;
        self.stats.input_frames_total = self
            .stats
            .input_frames_total
            .saturating_add(stereo_frames.len() as u64);
        self.input_frames_in_window = self
            .input_frames_in_window
            .saturating_add(stereo_frames.len() as u64);

        self.controller
            .observe_packet(qpc_100ns, self.stats.input_frames_total, flags);

        if flags.silent {
            self.in_staging_l
                .resize(self.in_staging_l.len() + stereo_frames.len(), 0.0);
            self.in_staging_r
                .resize(self.in_staging_r.len() + stereo_frames.len(), 0.0);
        } else {
            self.in_staging_l.reserve(stereo_frames.len());
            self.in_staging_r.reserve(stereo_frames.len());
            for &[l, r] in stereo_frames {
                self.in_staging_l.push(if l.is_finite() { l } else { 0.0 });
                self.in_staging_r.push(if r.is_finite() { r } else { 0.0 });
            }
        }

        self.process_ready_chunks()
    }

    fn process_ready_chunks(&mut self) -> Result<(), String> {
        while self.in_staging_l.len() >= self.in_chunk_frames {
            let chunk = self.in_chunk_frames;
            self.in_scratch[0][..chunk].copy_from_slice(&self.in_staging_l[..chunk]);
            self.in_scratch[1][..chunk].copy_from_slice(&self.in_staging_r[..chunk]);
            self.in_staging_l.drain(..chunk);
            self.in_staging_r.drain(..chunk);

            let (_consumed, produced) = self
                .resampler
                .process_into_buffer(&self.in_scratch, &mut self.out_scratch, None)
                .map_err(|e| format!("rubato process_into_buffer falhou: {e}"))?;

            // Empurra todos os quadros gerados (ex.: 479, 480 ou 481) na FIFO de 48 kHz pós-SincFixedIn.
            for i in 0..produced {
                self.out_fifo
                    .push_back([self.out_scratch[0][i], self.out_scratch[1][i]]);
            }
            self.stats.output_frames_emitted = self
                .stats
                .output_frames_emitted
                .saturating_add(produced as u64);

            // Aplica teto rígido de 250 ms descartando amostras mais antigas se estourar.
            if self.out_fifo.len() > self.max_fifo_frames {
                let drop_count = self.out_fifo.len() - self.max_fifo_frames;
                self.out_fifo.drain(..drop_count);
                self.stats.overflow_dropped_frames = self
                    .stats
                    .overflow_dropped_frames
                    .saturating_add(drop_count as u64);
            }
        }
        Ok(())
    }

    /// Retira exatamente `out_block.len()` quadros (tipicamente 480 = 10 ms a 48 kHz) da FIFO
    /// pós-resampler para o mixer de bloco fixo, executando o controlador PI a cada 500 ms.
    pub fn pull_block(&mut self, out_block: &mut [[f32; AUDIO_CHANNELS]]) -> PullBlockOutcome {
        let needed = out_block.len();
        self.stats.blocks_pulled = self.stats.blocks_pulled.saturating_add(1);

        // Detecção defensiva de ociosidade caso o chamador não tenha invocado `notify_idle()`
        // explicitamente (ex.: > 80 ms consecutivos de pulls sem chegada de nenhum pacote).
        if self.input_frames_in_window == 0 {
            self.silent_pulls_without_input = self.silent_pulls_without_input.saturating_add(1);
            if self.silent_pulls_without_input >= 8 && self.out_fifo.len() < needed {
                self.notify_idle();
            }
        }

        let mut had_underrun = false;
        let mut filled_with_idle_silence = false;

        if self.out_fifo.len() >= needed {
            for slot in out_block.iter_mut() {
                *slot = self.out_fifo.pop_front().unwrap_or([0.0, 0.0]);
            }
        } else {
            let avail = self.out_fifo.len();
            for slot in out_block.iter_mut().take(avail) {
                *slot = self.out_fifo.pop_front().unwrap_or([0.0, 0.0]);
            }
            for slot in out_block.iter_mut().skip(avail) {
                *slot = [0.0, 0.0];
            }
            let missing = needed - avail;
            if self.controller.is_idle() {
                filled_with_idle_silence = true;
                self.stats.silence_idle_blocks = self.stats.silence_idle_blocks.saturating_add(1);
            } else {
                had_underrun = true;
                self.stats.underrun_blocks = self.stats.underrun_blocks.saturating_add(1);
                self.stats.underrun_frames = self
                    .stats
                    .underrun_frames
                    .saturating_add(missing as u64);
            }
        }

        self.frames_since_pi_update = self.frames_since_pi_update.saturating_add(needed);
        if self.frames_since_pi_update >= PI_UPDATE_INTERVAL_FRAMES {
            let dt_secs =
                (self.frames_since_pi_update as f64) / f64::from(self.cfg.output_sample_rate);
            self.frames_since_pi_update = 0;

            if self.input_frames_in_window == 0 {
                // Nenhum pacote chegou na janela inteira de 500 ms -> congela PI sem windup.
                self.notify_idle();
            } else {
                self.input_frames_in_window = 0;
                let occ_ms = self.effective_occupancy_ms();
                if let Some(new_ppm) = self.controller.update_pi(occ_ms, dt_secs) {
                    let rel_ratio = 1.0 + new_ppm * 1e-6;
                    let _ = self.resampler.set_resample_ratio_relative(rel_ratio, true);
                }
            }
        }

        PullBlockOutcome {
            frames_written: needed,
            had_underrun,
            filled_with_idle_silence,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_controller_sign_reduces_ratio_when_queue_is_full() {
        let cfg = ResamplerConfig::for_input_rate(48_000);
        let mut pi = DriftPiController::new(&cfg);

        // Fila acima de 50 ms (60 ms -> erro +10 ms) deve reduzir razão saída/entrada (ppm negativo).
        let ppm = pi.update_pi(60.0, 0.5).expect("atualização PI ativa");
        assert!(ppm < 0.0, "esperava ppm negativo para drenar fila cheia, recebeu {ppm}");
        assert!(ppm >= -MAX_STEP_PPM_PER_UPDATE);
    }

    #[test]
    fn pi_controller_freezes_and_resets_integrator_when_idle() {
        let cfg = ResamplerConfig::for_input_rate(48_000);
        let mut pi = DriftPiController::new(&cfg);

        // Simula leve erro positivo ativo antes de ficar ocioso.
        let _ = pi.update_pi(40.0, 0.5);
        assert!(pi.integral_ms_s().abs() > 0.0);

        pi.notify_idle();
        assert!(pi.is_idle());
        assert_eq!(pi.integral_ms_s(), 0.0);
        // Atualizações enquanto ocioso são ignoradas (sem saturar em +300 ppm).
        for _ in 0..100 {
            assert!(pi.update_pi(0.0, 0.5).is_none());
        }
        assert_eq!(pi.integral_ms_s(), 0.0);
        assert!(pi.applied_correction_ppm().abs() < 1.0);
    }
}
