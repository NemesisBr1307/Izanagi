use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Unidades de 100 ns por segundo (mesma escala de WGC `SystemRelativeTime` e WASAPI QPC).
pub const HNS_PER_SECOND: i64 = 10_000_000;
/// Unidades de 100 ns por milissegundo.
pub const HNS_PER_MS: i64 = 10_000;
/// Frequência padrão usada pelo relógio falso (10 MHz, comum no Windows 10/11).
pub const DEFAULT_FAKE_QPC_FREQUENCY: i64 = 10_000_000;
/// Escala de tempo de vídeo no fMP4 (90 kHz).
pub const VIDEO_TIMESCALE_HZ: i64 = 90_000;
/// Escala de tempo de áudio no fMP4 (48 kHz).
pub const AUDIO_TIMESCALE_HZ: i64 = 48_000;
/// Limiar padrão de salto de UTC (5 segundos) para suspender expiração por relógio de parede.
pub const UTC_JUMP_THRESHOLD_MS: i64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClockError {
    InvalidFrequency(i64),
    Overflow,
    NegativeRelativeTime(i64),
}

impl std::fmt::Display for ClockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidFrequency(freq) => write!(f, "frequência QPC inválida: {freq}"),
            Self::Overflow => write!(f, "overflow aritmético na conversão de timestamp"),
            Self::NegativeRelativeTime(t) => {
                write!(f, "timestamp relativo negativo não permitido: {t} (100 ns)")
            }
        }
    }
}

impl std::error::Error for ClockError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimestampCheck {
    Monotonic,
    Regression { previous_100ns: i64, observed_100ns: i64 },
    LargeJump { delta_100ns: i64 },
}

/// Converte ticks absolutos QPC em unidades de 100 ns usando aritmética inteira de 128 bits:
/// `ticks * 10_000_000 / frequencia` (seção 6.1).
pub fn qpc_ticks_to_100ns(ticks: i64, frequency: i64) -> Result<i64, ClockError> {
    if frequency <= 0 {
        return Err(ClockError::InvalidFrequency(frequency));
    }
    let numerator = i128::from(ticks)
        .checked_mul(i128::from(HNS_PER_SECOND))
        .ok_or(ClockError::Overflow)?;
    let result = numerator.div_euclid(i128::from(frequency));
    i64::try_from(result).map_err(|_| ClockError::Overflow)
}

/// Calcula o tempo relativo em unidades de 100 ns subtraindo a origem convertida (seção 6.1).
pub fn relative_100ns_from_qpc(
    now_qpc: i64,
    origin_qpc: i64,
    frequency: i64,
) -> Result<i64, ClockError> {
    let now_100ns = qpc_ticks_to_100ns(now_qpc, frequency)?;
    let origin_100ns = qpc_ticks_to_100ns(origin_qpc, frequency)?;
    now_100ns
        .checked_sub(origin_100ns)
        .ok_or(ClockError::Overflow)
}

/// `timestamp_ms = floor(t_rel_100ns / 10_000)` (seção 6.1).
pub fn hns_to_ms_floor(t_rel_100ns: i64) -> i64 {
    t_rel_100ns.div_euclid(HNS_PER_MS)
}

/// Converte tempo relativo em 100 ns diretamente para ticks de vídeo (90 kHz) em 128 bits,
/// sem acumular durações arredondadas.
pub fn hns_to_video_90khz(t_rel_100ns: i64) -> Result<i64, ClockError> {
    if t_rel_100ns < 0 {
        return Err(ClockError::NegativeRelativeTime(t_rel_100ns));
    }
    let scaled = i128::from(t_rel_100ns)
        .checked_mul(i128::from(VIDEO_TIMESCALE_HZ))
        .ok_or(ClockError::Overflow)?
        / i128::from(HNS_PER_SECOND);
    i64::try_from(scaled).map_err(|_| ClockError::Overflow)
}

/// Converte tempo relativo em 100 ns diretamente para ticks de áudio (48 kHz) em 128 bits,
/// sem acumular durações arredondadas.
pub fn hns_to_audio_48khz(t_rel_100ns: i64) -> Result<i64, ClockError> {
    if t_rel_100ns < 0 {
        return Err(ClockError::NegativeRelativeTime(t_rel_100ns));
    }
    let scaled = i128::from(t_rel_100ns)
        .checked_mul(i128::from(AUDIO_TIMESCALE_HZ))
        .ok_or(ClockError::Overflow)?
        / i128::from(HNS_PER_SECOND);
    i64::try_from(scaled).map_err(|_| ClockError::Overflow)
}

/// Detecta divergência significativa entre o avanço monotônico e o avanço do relógio UTC
/// (ex.: alteração manual da hora do Windows ou salto NTP).
pub fn detect_utc_jump_ms(
    prev_monotonic_ms: i64,
    curr_monotonic_ms: i64,
    prev_utc_ms: i64,
    curr_utc_ms: i64,
    threshold_ms: i64,
) -> Option<i64> {
    let mono_delta = curr_monotonic_ms.saturating_sub(prev_monotonic_ms);
    let utc_delta = curr_utc_ms.saturating_sub(prev_utc_ms);
    let drift = utc_delta.saturating_sub(mono_delta);
    if drift.abs() >= threshold_ms.abs() {
        Some(drift)
    } else {
        None
    }
}

/// Origem comum de tempo de uma sessão de gravação (seção 6.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionClock {
    pub started_utc_ms: i64,
    pub qpc_origin: i64,
    pub qpc_frequency: i64,
    pub last_emitted_100ns: Option<i64>,
}

impl SessionClock {
    pub fn new(
        started_utc_ms: i64,
        qpc_origin: i64,
        qpc_frequency: i64,
    ) -> Result<Self, ClockError> {
        if qpc_frequency <= 0 {
            return Err(ClockError::InvalidFrequency(qpc_frequency));
        }
        Ok(Self {
            started_utc_ms,
            qpc_origin,
            qpc_frequency,
            last_emitted_100ns: None,
        })
    }

    pub fn relative_100ns(&self, qpc_ticks: i64) -> Result<i64, ClockError> {
        relative_100ns_from_qpc(qpc_ticks, self.qpc_origin, self.qpc_frequency)
    }

    pub fn relative_ms(&self, qpc_ticks: i64) -> Result<i64, ClockError> {
        Ok(hns_to_ms_floor(self.relative_100ns(qpc_ticks)?))
    }

    /// Deriva o carimbo UTC do segmento a partir da origem UTC da sessão + tempo relativo,
    /// isolando durações de ajustes manuais do relógio do sistema.
    pub fn utc_ms_for_relative_ms(&self, relative_ms: i64) -> i64 {
        self.started_utc_ms.saturating_add(relative_ms)
    }

    /// Converte uma posição WASAPI/WGC que já chega em unidades absolutas de 100 ns
    /// sem reaplicar a frequência QPC (seção 6.1).
    pub fn relative_100ns_from_absolute_hns(&self, abs_100ns: i64) -> Result<i64, ClockError> {
        let origin_100ns = qpc_ticks_to_100ns(self.qpc_origin, self.qpc_frequency)?;
        abs_100ns
            .checked_sub(origin_100ns)
            .ok_or(ClockError::Overflow)
    }

    /// Verifica monotonicidade de um timestamp relativo em 100 ns e avança o marcador
    /// apenas se não houver regressão.
    pub fn observe_100ns(
        &mut self,
        observed_100ns: i64,
        large_jump_threshold_100ns: i64,
    ) -> TimestampCheck {
        if let Some(prev) = self.last_emitted_100ns {
            if observed_100ns <= prev {
                return TimestampCheck::Regression {
                    previous_100ns: prev,
                    observed_100ns,
                };
            }
            let delta = observed_100ns.saturating_sub(prev);
            self.last_emitted_100ns = Some(observed_100ns);
            if large_jump_threshold_100ns > 0 && delta >= large_jump_threshold_100ns {
                return TimestampCheck::LargeJump { delta_100ns: delta };
            }
            TimestampCheck::Monotonic
        } else {
            self.last_emitted_100ns = Some(observed_100ns);
            TimestampCheck::Monotonic
        }
    }
}

/// Interface de relógio monotônico + UTC injetável para produção e testes determinísticos.
pub trait Clock: Send + Sync {
    fn qpc_frequency(&self) -> i64;
    fn now_qpc(&self) -> i64;
    fn now_utc_ms(&self) -> i64;

    fn now_100ns(&self) -> i64 {
        qpc_ticks_to_100ns(self.now_qpc(), self.qpc_frequency()).unwrap_or(0)
    }

    fn now_monotonic_ms(&self) -> i64 {
        hns_to_ms_floor(self.now_100ns())
    }

    fn start_session_clock(&self) -> Result<SessionClock, ClockError> {
        SessionClock::new(self.now_utc_ms(), self.now_qpc(), self.qpc_frequency())
    }
}

/// Relógio real baseado em `QueryPerformanceCounter`/`QueryPerformanceFrequency` no Windows.
#[derive(Debug, Clone)]
pub struct SystemClock {
    frequency: i64,
    #[cfg(not(windows))]
    epoch: std::time::Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::System::Performance::QueryPerformanceFrequency;
            let mut freq: i64 = 0;
            unsafe {
                let _ = QueryPerformanceFrequency(&mut freq);
            }
            let frequency = if freq > 0 {
                freq
            } else {
                DEFAULT_FAKE_QPC_FREQUENCY
            };
            Self { frequency }
        }

        #[cfg(not(windows))]
        {
            Self {
                frequency: DEFAULT_FAKE_QPC_FREQUENCY,
                epoch: std::time::Instant::now(),
            }
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn qpc_frequency(&self) -> i64 {
        self.frequency
    }

    fn now_qpc(&self) -> i64 {
        #[cfg(windows)]
        {
            use windows::Win32::System::Performance::QueryPerformanceCounter;
            let mut counter: i64 = 0;
            unsafe {
                let _ = QueryPerformanceCounter(&mut counter);
            }
            counter
        }

        #[cfg(not(windows))]
        {
            let elapsed_ns = self.epoch.elapsed().as_nanos();
            let ticks = (elapsed_ns / 100).min(i64::MAX as u128);
            ticks as i64
        }
    }

    fn now_utc_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0)
    }
}

#[derive(Debug)]
struct FakeClockState {
    qpc_frequency: i64,
    qpc_ticks: AtomicI64,
    utc_ms: AtomicI64,
}

/// Relógio falso determinístico para testes unitários e de integração.
#[derive(Debug, Clone)]
pub struct FakeClock {
    inner: Arc<FakeClockState>,
}

impl FakeClock {
    pub fn new(start_utc_ms: i64, start_qpc: i64, qpc_frequency: i64) -> Self {
        assert!(qpc_frequency > 0, "frequência QPC deve ser positiva");
        Self {
            inner: Arc::new(FakeClockState {
                qpc_frequency,
                qpc_ticks: AtomicI64::new(start_qpc),
                utc_ms: AtomicI64::new(start_utc_ms),
            }),
        }
    }

    pub fn new_10mhz(start_utc_ms: i64) -> Self {
        Self::new(start_utc_ms, 1_000_000_000, DEFAULT_FAKE_QPC_FREQUENCY)
    }

    /// Avança ambos QPC e UTC de forma coerente por `ms` milissegundos.
    pub fn advance_ms(&self, ms: u64) {
        let ticks = (i128::from(ms) * i128::from(self.inner.qpc_frequency)) / 1_000;
        self.inner
            .qpc_ticks
            .fetch_add(ticks as i64, Ordering::SeqCst);
        self.inner.utc_ms.fetch_add(ms as i64, Ordering::SeqCst);
    }

    pub fn advance_secs(&self, secs: u64) {
        self.advance_ms(secs.saturating_mul(1_000));
    }

    /// Avança em unidades exatas de 100 ns.
    pub fn advance_100ns(&self, hns: u64) {
        let ticks = (i128::from(hns) * i128::from(self.inner.qpc_frequency))
            / i128::from(HNS_PER_SECOND);
        self.inner
            .qpc_ticks
            .fetch_add(ticks as i64, Ordering::SeqCst);
        self.inner
            .utc_ms
            .fetch_add((hns / HNS_PER_MS as u64) as i64, Ordering::SeqCst);
    }

    /// Simula alteração manual da hora do sistema ou salto NTP sem alterar o QPC monotônico.
    pub fn set_utc_ms(&self, new_utc_ms: i64) {
        self.inner.utc_ms.store(new_utc_ms, Ordering::SeqCst);
    }

    pub fn jump_utc_ms(&self, delta_ms: i64) {
        self.inner.utc_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    /// Simula suspensão e retorno do Windows (avança tanto QPC quanto UTC).
    pub fn simulate_suspend_ms(&self, duration_ms: u64) {
        self.advance_ms(duration_ms);
    }
}

impl Clock for FakeClock {
    fn qpc_frequency(&self) -> i64 {
        self.inner.qpc_frequency
    }

    fn now_qpc(&self) -> i64 {
        self.inner.qpc_ticks.load(Ordering::SeqCst)
    }

    fn now_utc_ms(&self) -> i64 {
        self.inner.utc_ms.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_hour_session_conversions_avoid_overflow_and_drift() {
        let freq = 3_579_545i64; // Frequência QPC não-redonda real de hardware
        let origin = 9_000_000_000_000i64;
        let two_hours_ticks = freq * 7_200;
        let rel_100ns = relative_100ns_from_qpc(origin + two_hours_ticks, origin, freq)
            .expect("conversão de 2 horas em 128 bits");
        assert_eq!(rel_100ns, 7_200 * HNS_PER_SECOND);
        assert_eq!(hns_to_ms_floor(rel_100ns), 7_200_000);
        assert_eq!(hns_to_video_90khz(rel_100ns).unwrap(), 7_200 * 90_000);
        assert_eq!(hns_to_audio_48khz(rel_100ns).unwrap(), 7_200 * 48_000);
    }

    #[test]
    fn manual_utc_change_does_not_affect_monotonic_session_time() {
        let clock = FakeClock::new_10mhz(1_700_000_000_000);
        let session = clock.start_session_clock().unwrap();

        clock.advance_secs(30);
        // Usuário atrasa o relógio do Windows em 1 hora manualmente.
        clock.jump_utc_ms(-3_600_000);

        let rel_ms = session.relative_ms(clock.now_qpc()).unwrap();
        assert_eq!(rel_ms, 30_000);
        assert_eq!(
            session.utc_ms_for_relative_ms(rel_ms),
            1_700_000_030_000
        );
    }
}
