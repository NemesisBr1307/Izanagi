use crate::audio::process_loopback::{
    AudioCaptureMode, AudioSourceKind, CapturedAudioEvent, OverlapResolution, ProcessKey,
    MAX_ROOTS_PER_SOURCE,
};
use crate::audio::resample::{
    AdaptiveResampler, PacketTimingFlags, ResamplerConfig, ResamplerStats, AUDIO_CHANNELS,
    AUDIO_SAMPLE_RATE_HZ, MIXER_BLOCK_FRAMES,
};
use crate::engine::clock::{hns_to_audio_48khz, HNS_PER_SECOND};
use crate::engine::config::AudioMixConfig;
use crate::media::{SOURCE_MASK_DISCORD, SOURCE_MASK_GAME, SOURCE_MASK_MIC};
use std::collections::{BTreeMap, HashSet};

/// Teto do limitador de pico na trilha `Mix` (~ -0.26 dBFS) para evitar clipping rígido no PCM16.
pub const DEFAULT_LIMITER_CEILING: f32 = 0.97;

/// Limitador de pico estéreo com ataque imediato e liberação suave (50 ms a 48 kHz) para a trilha
/// `Mix` pré-mixada (seção 6.3).
#[derive(Debug, Clone)]
pub struct PeakLimiter {
    ceiling: f32,
    release_coeff: f32,
    gain: f32,
    peaks_clamped: u64,
}

impl PeakLimiter {
    pub fn new(ceiling: f32, sample_rate: u32, release_ms: f32) -> Self {
        let safe_ceiling = ceiling.clamp(0.1, 0.999);
        let release_samples = ((f64::from(sample_rate.max(8_000)) * f64::from(release_ms.max(1.0)))
            / 1_000.0)
            .max(1.0);
        let release_coeff = (-1.0 / release_samples).exp() as f32;
        Self {
            ceiling: safe_ceiling,
            release_coeff,
            gain: 1.0,
            peaks_clamped: 0,
        }
    }

    pub fn default_48k() -> Self {
        Self::new(DEFAULT_LIMITER_CEILING, AUDIO_SAMPLE_RATE_HZ, 50.0)
    }

    pub fn current_gain(&self) -> f32 {
        self.gain
    }

    pub fn peaks_clamped(&self) -> u64 {
        self.peaks_clamped
    }

    pub fn reset(&mut self) {
        self.gain = 1.0;
    }

    /// Processa um bloco estéreo `f32` in-place garantindo que `|L| <= ceiling` e `|R| <= ceiling`.
    pub fn process_block_in_place(&mut self, frames: &mut [[f32; AUDIO_CHANNELS]]) {
        for frame in frames.iter_mut() {
            let l = if frame[0].is_finite() { frame[0] } else { 0.0 };
            let r = if frame[1].is_finite() { frame[1] } else { 0.0 };
            let peak = l.abs().max(r.abs());

            // Joelho suave apenas nos picos. Voz em nível normal mantém ganho unitário.
            let knee = self.ceiling * 0.85;
            let target_gain = if peak > knee {
                self.peaks_clamped = self.peaks_clamped.saturating_add(1);
                let width = self.ceiling - knee;
                (knee + width * ((peak - knee) / width).tanh()) / peak
            } else {
                1.0
            };

            if target_gain < self.gain {
                // Ataque instantâneo para garantir brickwall sem overshoot.
                self.gain = target_gain;
            } else {
                // Liberação suave exponencial de volta ao ganho unitário.
                self.gain = target_gain + self.release_coeff * (self.gain - target_gain);
            }

            frame[0] = (l * self.gain).clamp(-1.0, 1.0);
            frame[1] = (r * self.gain).clamp(-1.0, 1.0);
        }
    }
}

/// Converte quadros estéreo `f32` (`[-1.0, 1.0]`) para PCM16 intercalado (`L0, R0, L1, R1, ...`)
/// pronto para os encoders AAC-LC do Media Foundation.
pub fn f32_stereo_to_pcm16_interleaved(
    frames: &[[f32; AUDIO_CHANNELS]],
    out: &mut Vec<i16>,
) {
    out.clear();
    out.reserve(frames.len() * AUDIO_CHANNELS);
    for &[l, r] in frames {
        out.push(f32_sample_to_i16(l));
        out.push(f32_sample_to_i16(r));
    }
}

#[inline]
fn f32_sample_to_i16(v: f32) -> i16 {
    if !v.is_finite() {
        return 0;
    }
    let clamped = v.clamp(-1.0, 1.0);
    (clamped * 32_767.0).round() as i16
}

/// Bloco sincronizado de 10 ms (480 quadros estéreo a 48 kHz) com as 4 trilhas de áudio prontas
/// para os 4 encoders AAC-LC independentes (Jogo, Discord, Microfone e Mix).
#[derive(Debug, Clone)]
pub struct MixedAudioBlock {
    pub run_no: u32,
    /// PTS inicial do bloco na base de 48 kHz alinhada ao `SessionClock`.
    pub pts_48k: u64,
    /// PTS inicial equivalente em unidades de 100 ns relativo à sessão.
    pub pts_100ns: i64,
    /// Máscara de fontes disponíveis (`SOURCE_MASK_GAME=1`, `SOURCE_MASK_DISCORD=2`, `SOURCE_MASK_MIC=4`).
    pub source_mask: u8,
    pub game_f32: Vec<[f32; AUDIO_CHANNELS]>,
    pub discord_f32: Vec<[f32; AUDIO_CHANNELS]>,
    pub mic_f32: Vec<[f32; AUDIO_CHANNELS]>,
    pub mix_f32: Vec<[f32; AUDIO_CHANNELS]>,
}

impl MixedAudioBlock {
    pub fn track_f32(&self, track_index: usize) -> &[[f32; AUDIO_CHANNELS]] {
        match track_index {
            0 => &self.game_f32,
            1 => &self.discord_f32,
            2 => &self.mic_f32,
            _ => &self.mix_f32,
        }
    }
}

/// Diagnóstico consolidado do mixer (ocupação, atraso interno, clientes ativos e underruns).
#[derive(Debug, Clone, Default)]
pub struct MixerTelemetry {
    pub run_no: u32,
    pub next_pts_48k: u64,
    pub blocks_mixed: u64,
    pub game_clients: usize,
    pub discord_clients: usize,
    pub mic_active: bool,
    pub max_internal_delay_frames: usize,
    pub limiter_peaks_clamped: u64,
    pub total_underrun_blocks: u64,
}

/// Mixer fixo de 48 kHz (blocos de 480 amostras = 10 ms) que agrega até 4 clientes WASAPI por
/// fonte (`Jogo`, `Discord`) + 1 `Microfone`, produzindo 4 trilhas sincronizadas (`Jogo`, `Discord`,
/// `Microfone` e `Mix`) com isolamento, mutes de privacidade, ganhos configuráveis e limitador de pico.
pub struct AudioMixer48k {
    capture_mode: AudioCaptureMode,
    mix_config: AudioMixConfig,
    run_no: u32,
    next_pts_48k: u64,
    blocks_mixed: u64,
    game_clients: BTreeMap<ProcessKey, AdaptiveResampler>,
    discord_clients: BTreeMap<ProcessKey, AdaptiveResampler>,
    silenced_game_roots: HashSet<ProcessKey>,
    silenced_discord_roots: HashSet<ProcessKey>,
    mic_resampler: Option<AdaptiveResampler>,
    mic_available: bool,
    limiter: PeakLimiter,
    /// Scratch pré-alocado para pull de 480 quadros de cada cliente (evita realocação no tick).
    client_scratch: Vec<[f32; AUDIO_CHANNELS]>,
}

impl AudioMixer48k {
    /// Um mixer novo pode começar depois de uma pausa anterior ao primeiro IDR.
    #[cfg(windows)]
    pub(crate) fn for_capture_run(mode: AudioCaptureMode, config: AudioMixConfig, run: u32, pts: i64) -> Self {
        let mut mixer = Self::new(mode, config);
        mixer.run_no = run;
        mixer.next_pts_48k = hns_to_audio_48khz(pts.max(0)).unwrap_or_default() as u64;
        mixer
    }

    pub fn new(capture_mode: AudioCaptureMode, mix_config: AudioMixConfig) -> Self {
        Self {
            capture_mode,
            mix_config,
            run_no: 1,
            next_pts_48k: 0,
            blocks_mixed: 0,
            game_clients: BTreeMap::new(),
            discord_clients: BTreeMap::new(),
            silenced_game_roots: HashSet::new(),
            silenced_discord_roots: HashSet::new(),
            mic_resampler: None,
            mic_available: false,
            limiter: PeakLimiter::default_48k(),
            client_scratch: vec![[0.0; AUDIO_CHANNELS]; MIXER_BLOCK_FRAMES],
        }
    }

    pub fn capture_mode(&self) -> &AudioCaptureMode {
        &self.capture_mode
    }

    pub fn mix_config(&self) -> &AudioMixConfig {
        &self.mix_config
    }

    pub fn set_mix_config(&mut self, cfg: AudioMixConfig) {
        self.mix_config = cfg;
    }

    pub fn run_no(&self) -> u32 {
        self.run_no
    }

    pub fn next_pts_48k(&self) -> u64 {
        self.next_pts_48k
    }

    pub fn set_mic_available(&mut self, available: bool) {
        self.mic_available = available;
        if !available {
            self.mic_resampler = None;
        }
    }

    /// Aplica resolução de sobreposição entre árvores de Jogo e Discord (silencia raízes ambíguas).
    pub fn apply_overlap_resolution(&mut self, overlap: &OverlapResolution) {
        self.silenced_game_roots = overlap.silenced_game_roots.iter().copied().collect();
        self.silenced_discord_roots = overlap.silenced_discord_roots.iter().copied().collect();
    }

    /// Registra ou assegura um cliente resampler para uma raiz de `Jogo` ou `Discord`.
    /// Respeita estritamente o modo reduzido (Windows 10 < 20348) e o teto de 4 raízes por fonte.
    pub fn ensure_process_client(
        &mut self,
        source: AudioSourceKind,
        key: ProcessKey,
        input_sample_rate: u32,
    ) -> Result<bool, String> {
        if !self.capture_mode.supports_process_loopback() {
            return Ok(false);
        }

        let map = match source {
            AudioSourceKind::Game => &mut self.game_clients,
            AudioSourceKind::Discord => &mut self.discord_clients,
            AudioSourceKind::Microphone => return Ok(false),
        };

        if let Some(existing) = map.get(&key) {
            if existing.config().input_sample_rate == input_sample_rate {
                return Ok(true);
            }
        }

        if !map.contains_key(&key) && map.len() >= MAX_ROOTS_PER_SOURCE {
            return Ok(false);
        }

        let resampler = AdaptiveResampler::new(ResamplerConfig::for_input_rate(input_sample_rate))?;
        map.insert(key, resampler);
        Ok(true)
    }

    /// Remove um cliente encerrado/substituído e descarta sua fila antiga antes de somar novos.
    pub fn remove_process_client(&mut self, source: AudioSourceKind, key: ProcessKey) {
        match source {
            AudioSourceKind::Game => {
                self.game_clients.remove(&key);
                self.silenced_game_roots.remove(&key);
            }
            AudioSourceKind::Discord => {
                self.discord_clients.remove(&key);
                self.silenced_discord_roots.remove(&key);
            }
            AudioSourceKind::Microphone => {
                self.mic_resampler = None;
                self.mic_available = false;
            }
        }
    }

    /// Alimenta o resampler de um cliente de `Jogo` ou `Discord` com um pacote estéreo.
    pub fn push_process_packet(
        &mut self,
        source: AudioSourceKind,
        key: ProcessKey,
        input_sample_rate: u32,
        stereo_frames: &[[f32; AUDIO_CHANNELS]],
        qpc_100ns: Option<i64>,
        flags: PacketTimingFlags,
    ) -> Result<(), String> {
        if !self.capture_mode.supports_process_loopback() {
            return Ok(());
        }
        if !self.ensure_process_client(source, key, input_sample_rate)? {
            return Ok(());
        }
        let map = match source {
            AudioSourceKind::Game => &mut self.game_clients,
            AudioSourceKind::Discord => &mut self.discord_clients,
            AudioSourceKind::Microphone => return Ok(()),
        };
        if let Some(resampler) = map.get_mut(&key) {
            resampler.push_stereo_packet(stereo_frames, qpc_100ns, flags)?;
        }
        Ok(())
    }

    /// Propaga evento WASAPI completo (`Packet`, `Idle`, `StreamLost`) para o cliente indicado.
    pub fn push_process_event(
        &mut self,
        source: AudioSourceKind,
        key: ProcessKey,
        event: CapturedAudioEvent,
    ) -> Result<(), String> {
        if !self.capture_mode.supports_process_loopback() {
            return Ok(());
        }
        match event {
            CapturedAudioEvent::Packet {
                frames_stereo,
                sample_rate,
                qpc_100ns,
                flags,
                ..
            } => self.push_process_packet(
                source,
                key,
                sample_rate,
                &frames_stereo,
                qpc_100ns,
                flags,
            ),
            CapturedAudioEvent::Idle => {
                let map = match source {
                    AudioSourceKind::Game => &mut self.game_clients,
                    AudioSourceKind::Discord => &mut self.discord_clients,
                    AudioSourceKind::Microphone => return Ok(()),
                };
                if let Some(resampler) = map.get_mut(&key) {
                    resampler.notify_idle();
                }
                Ok(())
            }
            CapturedAudioEvent::StreamLost { .. } => {
                let map = match source {
                    AudioSourceKind::Game => &mut self.game_clients,
                    AudioSourceKind::Discord => &mut self.discord_clients,
                    AudioSourceKind::Microphone => return Ok(()),
                };
                if let Some(resampler) = map.get_mut(&key) {
                    resampler.reset();
                }
                Ok(())
            }
        }
    }

    /// Alimenta o cliente de Microfone (respeitando `microphone_enabled`).
    pub fn push_microphone_packet(
        &mut self,
        input_sample_rate: u32,
        stereo_frames: &[[f32; AUDIO_CHANNELS]],
        qpc_100ns: Option<i64>,
        flags: PacketTimingFlags,
    ) -> Result<(), String> {
        if !self.mix_config.microphone_enabled {
            self.mic_available = false;
            return Ok(());
        }
        let needs_new = self
            .mic_resampler
            .as_ref()
            .map(|r| r.config().input_sample_rate != input_sample_rate)
            .unwrap_or(true);
        if needs_new {
            self.mic_resampler =
                Some(AdaptiveResampler::new(ResamplerConfig::for_input_rate(
                    input_sample_rate,
                ))?);
        }
        self.mic_available = true;
        if let Some(ref mut resampler) = self.mic_resampler {
            resampler.push_stereo_packet(stereo_frames, qpc_100ns, flags)?;
        }
        Ok(())
    }

    pub fn push_microphone_event(&mut self, event: CapturedAudioEvent) -> Result<(), String> {
        match event {
            CapturedAudioEvent::Packet {
                frames_stereo,
                sample_rate,
                qpc_100ns,
                flags,
                ..
            } => self.push_microphone_packet(sample_rate, &frames_stereo, qpc_100ns, flags),
            CapturedAudioEvent::Idle => {
                if let Some(ref mut r) = self.mic_resampler {
                    r.notify_idle();
                }
                Ok(())
            }
            CapturedAudioEvent::StreamLost { .. } => {
                self.mic_available = false;
                if let Some(ref mut r) = self.mic_resampler {
                    r.reset();
                }
                Ok(())
            }
        }
    }

    /// Sinaliza ociosidade (`GetNextPacketSize == 0`) em um cliente específico de `Jogo`/`Discord`.
    pub fn notify_process_idle(&mut self, source: AudioSourceKind, key: ProcessKey) {
        let map = match source {
            AudioSourceKind::Game => &mut self.game_clients,
            AudioSourceKind::Discord => &mut self.discord_clients,
            AudioSourceKind::Microphone => return,
        };
        if let Some(resampler) = map.get_mut(&key) {
            resampler.notify_idle();
        }
    }

    /// Retorna estatísticas do resampler de um cliente específico para telemetria/testes.
    pub fn process_client_stats(
        &self,
        source: AudioSourceKind,
        key: ProcessKey,
    ) -> Option<ResamplerStats> {
        match source {
            AudioSourceKind::Game => self.game_clients.get(&key).map(|r| r.stats()),
            AudioSourceKind::Discord => self.discord_clients.get(&key).map(|r| r.stats()),
            AudioSourceKind::Microphone => self.mic_resampler.as_ref().map(|r| r.stats()),
        }
    }

    /// Prepara transição limpa na pausa `Paused(A)`: descarta filas antigas de clientes e limpa
    /// estado do limitador para não vazar áudio da fronteira incerta.
    pub fn on_pause(&mut self) {
        for r in self.game_clients.values_mut() {
            r.reset();
        }
        for r in self.discord_clients.values_mut() {
            r.reset();
        }
        if let Some(ref mut r) = self.mic_resampler {
            r.reset();
        }
        self.limiter.reset();
    }

    /// Retoma em um novo `run_no`, reancorando o cursor 48 kHz ao timestamp relativo da sessão
    /// (`resume_rel_100ns`) garantindo monotonicidade estrita.
    pub fn resume_run(&mut self, new_run_no: u32, resume_rel_100ns: i64) {
        self.on_pause();
        self.run_no = new_run_no.max(self.run_no.saturating_add(1));
        if let Ok(target_48k) = hns_to_audio_48khz(resume_rel_100ns.max(0)) {
            let target_u64 = target_48k as u64;
            if target_u64 > self.next_pts_48k {
                self.next_pts_48k = target_u64;
            }
        }
    }

    /// Calcula a máscara de fontes ativas (`segments.source_mask`, bits 1=Jogo, 2=Discord, 4=Mic).
    pub fn current_source_mask(&self) -> u8 {
        let mut mask = 0u8;
        if self.capture_mode.supports_process_loopback() {
            let game_active = self
                .game_clients
                .keys()
                .any(|k| !self.silenced_game_roots.contains(k));
            let discord_active = self
                .discord_clients
                .keys()
                .any(|k| !self.silenced_discord_roots.contains(k));
            if game_active {
                mask |= SOURCE_MASK_GAME;
            }
            if discord_active {
                mask |= SOURCE_MASK_DISCORD;
            }
        }
        if self.mix_config.microphone_enabled && self.mic_available {
            mask |= SOURCE_MASK_MIC;
        }
        mask
    }

    /// Produz o próximo bloco fixo de **480 amostras (10 ms a 48 kHz)** nas quatro trilhas
    /// sincronizadas (`Jogo`, `Discord`, `Microfone` e `Mix`), aplicando isolamento, mutes de
    /// privacidade, ganhos configuráveis e limitador de pico no `Mix`.
    pub fn mix_next_block(&mut self) -> MixedAudioBlock {
        let mut game_f32 = vec![[0.0f32; AUDIO_CHANNELS]; MIXER_BLOCK_FRAMES];
        let mut discord_f32 = vec![[0.0f32; AUDIO_CHANNELS]; MIXER_BLOCK_FRAMES];
        let mut mic_f32 = vec![[0.0f32; AUDIO_CHANNELS]; MIXER_BLOCK_FRAMES];
        let mut mix_f32 = vec![[0.0f32; AUDIO_CHANNELS]; MIXER_BLOCK_FRAMES];

        // 1. Agrega clientes da fonte Jogo (sempre executando pull para manter a cadência das FIFOs).
        for (key, resampler) in self.game_clients.iter_mut() {
            resampler.pull_block(&mut self.client_scratch);
            if self.capture_mode.supports_process_loopback()
                && !self.mix_config.game_muted
                && !self.silenced_game_roots.contains(key)
            {
                accumulate_clamped(&mut game_f32, &self.client_scratch);
            }
        }

        // 2. Agrega clientes da fonte Discord (silenciando raízes ambíguas se houver sobreposição).
        for (key, resampler) in self.discord_clients.iter_mut() {
            resampler.pull_block(&mut self.client_scratch);
            if self.capture_mode.supports_process_loopback()
                && !self.mix_config.discord_muted
                && !self.silenced_discord_roots.contains(key)
            {
                accumulate_clamped(&mut discord_f32, &self.client_scratch);
            }
        }

        // 3. Microfone isolado (mantém silêncio contínuo se desabilitado, mutado ou ausente).
        if let Some(ref mut resampler) = self.mic_resampler {
            resampler.pull_block(&mut self.client_scratch);
            if self.mix_config.microphone_enabled && self.mic_available && !self.mix_config.mic_muted
            {
                for (dst, src) in mic_f32.iter_mut().zip(self.client_scratch.iter()) {
                    dst[0] = src[0].clamp(-1.0, 1.0);
                    dst[1] = src[1].clamp(-1.0, 1.0);
                }
            }
        }

        // 4. Trilha Mix = soma ponderada pelos ganhos configuráveis + limitador de pico brickwall.
        let g_gain = if self.mix_config.game_muted {
            0.0
        } else {
            self.mix_config.game_gain.clamp(0.0, 4.0)
        };
        let d_gain = if self.mix_config.discord_muted {
            0.0
        } else {
            self.mix_config.discord_gain.clamp(0.0, 4.0)
        };
        let m_gain = if self.mix_config.mic_muted || !self.mix_config.microphone_enabled {
            0.0
        } else {
            self.mix_config.mic_gain.clamp(0.0, 2.0)
        };

        for i in 0..MIXER_BLOCK_FRAMES {
            mix_f32[i][0] =
                game_f32[i][0] * g_gain + discord_f32[i][0] * d_gain + mic_f32[i][0] * m_gain;
            mix_f32[i][1] =
                game_f32[i][1] * g_gain + discord_f32[i][1] * d_gain + mic_f32[i][1] * m_gain;
        }
        self.limiter.process_block_in_place(&mut mix_f32);

        let pts_48k = self.next_pts_48k;
        let pts_100ns = ((u128::from(pts_48k) * u128::from(HNS_PER_SECOND as u64))
            / u128::from(AUDIO_SAMPLE_RATE_HZ)) as i64;
        self.next_pts_48k = self
            .next_pts_48k
            .saturating_add(MIXER_BLOCK_FRAMES as u64);
        self.blocks_mixed = self.blocks_mixed.saturating_add(1);

        MixedAudioBlock {
            run_no: self.run_no,
            pts_48k,
            pts_100ns,
            source_mask: self.current_source_mask(),
            game_f32,
            discord_f32,
            mic_f32,
            mix_f32,
        }
    }

    pub fn telemetry(&self) -> MixerTelemetry {
        let mut max_delay = 0usize;
        let mut total_underruns = 0u64;
        for r in self.game_clients.values() {
            max_delay = max_delay.max(r.total_nominal_delay_frames());
            total_underruns = total_underruns.saturating_add(r.stats().underrun_blocks);
        }
        for r in self.discord_clients.values() {
            max_delay = max_delay.max(r.total_nominal_delay_frames());
            total_underruns = total_underruns.saturating_add(r.stats().underrun_blocks);
        }
        if let Some(ref r) = self.mic_resampler {
            max_delay = max_delay.max(r.total_nominal_delay_frames());
            total_underruns = total_underruns.saturating_add(r.stats().underrun_blocks);
        }

        MixerTelemetry {
            run_no: self.run_no,
            next_pts_48k: self.next_pts_48k,
            blocks_mixed: self.blocks_mixed,
            game_clients: self.game_clients.len(),
            discord_clients: self.discord_clients.len(),
            mic_active: self.mix_config.microphone_enabled && self.mic_available,
            max_internal_delay_frames: max_delay,
            limiter_peaks_clamped: self.limiter.peaks_clamped(),
            total_underrun_blocks: total_underruns,
        }
    }
}

fn accumulate_clamped(dst: &mut [[f32; AUDIO_CHANNELS]], src: &[[f32; AUDIO_CHANNELS]]) {
    for (d, s) in dst.iter_mut().zip(src.iter()) {
        d[0] = (d[0] + s[0]).clamp(-1.0, 1.0);
        d[1] = (d[1] + s[1]).clamp(-1.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_limiter_keeps_hot_mix_below_ceiling() {
        let mut limiter = PeakLimiter::default_48k();
        let mut block = vec![[1.8f32, -2.4f32]; MIXER_BLOCK_FRAMES];
        limiter.process_block_in_place(&mut block);

        for &[l, r] in &block {
            assert!(l.abs() <= DEFAULT_LIMITER_CEILING + 1e-4);
            assert!(r.abs() <= DEFAULT_LIMITER_CEILING + 1e-4);
        }
        assert!(limiter.peaks_clamped() > 0);
    }
}
