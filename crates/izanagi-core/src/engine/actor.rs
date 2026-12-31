use crate::capture::CropRect;
use crate::engine::clock::{
    detect_utc_jump_ms, hns_to_ms_floor, Clock, SessionClock, HNS_PER_MS, UTC_JUMP_THRESHOLD_MS,
};
use crate::engine::config::{AppConfig, ConfigError, ConfigPatch};
use crate::detect::rules::{
    AuthorizationSource, CatalogGameRule, DetectionDecision, DetectionRules,
    ForegroundWindowSnapshot, GameIdentity, GeometryKind, ProcessRuntimeIdentity, VetoReason,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;

/// Causa de entrada em um trecho (`segments.break_reason` na seção 7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BreakReason {
    Initial,
    Focus,
    Loss,
    Device,
}

impl BreakReason {
    pub fn as_sql_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Focus => "focus",
            Self::Loss => "loss",
            Self::Device => "device",
        }
    }
}

/// Motivo de encerramento de uma sessão de gravação.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionEndReason {
    Switch,
    ProcessExited,
    Disarmed,
    MediaConfigChanged,
    Shutdown,
}

/// Motivo de entrada em pausa.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PauseReason {
    FocusLost,
    Minimized,
    ScreenLocked,
    SystemSuspended,
    SourceLost,
    DeviceLost,
    DiskError,
    ProtectedContent,
    StoragePressure,
}

impl PauseReason {
    pub fn break_reason_on_resume(self) -> BreakReason {
        match self {
            Self::FocusLost | Self::Minimized | Self::ScreenLocked | Self::SystemSuspended => {
                BreakReason::Focus
            }
            Self::DeviceLost => BreakReason::Device,
            Self::SourceLost | Self::DiskError | Self::ProtectedContent | Self::StoragePressure => {
                BreakReason::Loss
            }
        }
    }

    pub fn requires_device_recreate(self) -> bool {
        matches!(self, Self::DeviceLost | Self::SourceLost)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaFaultKind {
    DiskError,
    DeviceLost,
    ProtectedContent,
    StoragePressure,
    WgcUnavailable,
    EncoderUnavailable,
    AudioUnavailable,
}

/// Resultado de pré-validação de prontidão antes de iniciar ou retomar captura (seção 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureReadiness {
    pub disk_ok: bool,
    pub encoder_ok: bool,
    pub audio_ok: bool,
    pub window_ok: bool,
}

impl CaptureReadiness {
    pub const fn all_ready() -> Self {
        Self {
            disk_ok: true,
            encoder_ok: true,
            audio_ok: true,
            window_ok: true,
        }
    }

    pub fn first_failure(&self) -> Option<MediaFaultKind> {
        if !self.disk_ok {
            Some(MediaFaultKind::DiskError)
        } else if !self.encoder_ok {
            Some(MediaFaultKind::EncoderUnavailable)
        } else if !self.audio_ok {
            Some(MediaFaultKind::AudioUnavailable)
        } else if !self.window_ok {
            Some(MediaFaultKind::WgcUnavailable)
        } else {
            None
        }
    }

    pub fn is_ready(&self) -> bool {
        self.first_failure().is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateTarget {
    pub runtime: ProcessRuntimeIdentity,
    pub identity: GameIdentity,
    pub source: AuthorizationSource,
    pub geometry: GeometryKind,
    pub ultrawide_crop: Option<CropRect>,
    pub first_seen_100ns: i64,
    pub last_seen_100ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveSession {
    pub session_id: u64,
    pub run_no: u32,
    pub generation: u64,
    pub runtime: ProcessRuntimeIdentity,
    pub identity: GameIdentity,
    pub source: AuthorizationSource,
    pub geometry: GeometryKind,
    pub ultrawide_crop: Option<CropRect>,
    pub clock: SessionClock,
    pub awaiting_idr: bool,
    pub last_break_reason: BreakReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PausedSession {
    pub session_id: u64,
    pub run_no: u32,
    /// Última geração invalidada (nenhum frame novo é aceito durante pausa).
    pub invalidated_generation: u64,
    pub runtime: ProcessRuntimeIdentity,
    pub identity: GameIdentity,
    pub source: AuthorizationSource,
    pub geometry: GeometryKind,
    pub ultrawide_crop: Option<CropRect>,
    pub clock: SessionClock,
    pub paused_at_100ns: i64,
    pub pause_reason: PauseReason,
    pub resources_released: bool,
    pub requires_new_session_on_resume: bool,
    pub pending_switch: Option<CandidateTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonState {
    Disarmed,
    Armed,
    Candidate(CandidateTarget),
    Recording(ActiveSession),
    Paused(PausedSession),
}

impl DaemonState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Disarmed => "disarmed",
            Self::Armed => "armed",
            Self::Candidate(_) => "candidate",
            Self::Recording(_) => "recording",
            Self::Paused(_) => "paused",
        }
    }
}

/// Eventos recebidos pelo ator único do daemon (seção 2.1 e 5).
#[derive(Debug, Clone, PartialEq)]
pub enum DaemonEvent {
    Arm,
    Disarm,
    ForegroundChanged {
        snapshot: ForegroundWindowSnapshot,
        readiness: CaptureReadiness,
    },
    Reconcile {
        foreground: Option<ForegroundWindowSnapshot>,
        /// Indica se o processo da sessão atual/pausada continua vivo (via handle de processo).
        tracked_process_alive: bool,
        readiness: CaptureReadiness,
    },
    ProcessExited {
        pid: u32,
        process_creation_time_100ns: u64,
    },
    /// Janela do jogo atualmente gravado foi minimizada (`IsIconic`).
    TrackedWindowMinimized,
    SourceLost,
    ScreenLocked,
    ScreenUnlocked,
    SystemSuspended,
    SystemResumed,
    MediaFault {
        kind: MediaFaultKind,
        media_config_changed: bool,
    },
    FirstIdrConfirmed {
        generation: u64,
    },
    ConfirmUnknownGame {
        exe_key: String,
        display_name: String,
    },
    /// Atalho/CLI `SaveLast`: fixa imediatamente `t_click` no relógio monotônico da sessão (seção 8.2).
    SaveLastRequested {
        duration_ms: u64,
        request_key: String,
    },
}

/// Efeitos observáveis emitidos pelo ator (sem I/O bloqueante na máquina de estados).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActorEffect {
    StateChanged {
        from: &'static str,
        to: &'static str,
    },
    StartSession {
        session_id: u64,
        run_no: u32,
        generation: u64,
        runtime: ProcessRuntimeIdentity,
        identity: GameIdentity,
        started_utc_ms: i64,
        qpc_origin: i64,
        qpc_frequency: i64,
        geometry: GeometryKind,
        ultrawide_crop: Option<CropRect>,
        break_reason: BreakReason,
    },
    InvalidateGeneration {
        session_id: u64,
        generation: u64,
        reason: PauseReason,
    },
    SealSafeSegment {
        session_id: u64,
        run_no: u32,
        paused_rel_ms: i64,
        reason: PauseReason,
    },
    ReleaseIdlePools {
        session_id: u64,
        paused_duration_ms: i64,
    },
    ResumeSession {
        session_id: u64,
        run_no: u32,
        generation: u64,
        runtime: ProcessRuntimeIdentity,
        gap_start_ms: i64,
        gap_end_ms: i64,
        break_reason: BreakReason,
        hwnd_changed: bool,
        reacquired_resources: bool,
        recreate_device: bool,
        geometry: GeometryKind,
        ultrawide_crop: Option<CropRect>,
    },
    CloseSession {
        session_id: u64,
        reason: SessionEndReason,
        ended_utc_ms: i64,
    },
    SuggestUnknownGame {
        identity: GameIdentity,
        geometry: GeometryKind,
        has_graphics_dll: bool,
        has_audio_activity: bool,
        module_probe_neutral: bool,
    },
    Fault {
        session_id: Option<u64>,
        kind: MediaFaultKind,
    },
    UtcJumpDetected {
        drift_ms: i64,
    },
    /// Efeito imediato emitido pelo ator ao receber `SaveLastRequested`: fixa `t_click` em
    /// 100 ns monotônicos e delimita `[in_ms, out_ms)` para reservar pins e snapshot de cauda.
    ReserveSaveLast {
        session_id: u64,
        run_no: u32,
        generation: u64,
        game_name: String,
        t_click_100ns: i64,
        in_ms: u64,
        out_ms: u64,
        request_key: String,
        session_paused: bool,
    },
}

/// Máquina de estados do ator único do daemon (seções 2.1 e 5).
pub struct DaemonActor {
    clock: Arc<dyn Clock>,
    config: AppConfig,
    rules: DetectionRules,
    state: DaemonState,
    next_session_id: u64,
    next_generation: u64,
    system_locked: bool,
    system_suspended: bool,
    suggested_unknown_keys: HashSet<String>,
    last_reconcile_mono_ms: i64,
    last_reconcile_utc_ms: i64,
}

impl DaemonActor {
    pub fn new(clock: Arc<dyn Clock>, mut config: AppConfig) -> Result<Self, ConfigError> {
        config.normalize();
        config.validate()?;
        let rules = build_rules(&config);
        let initial_mono_ms = clock.now_monotonic_ms();
        let initial_utc_ms = clock.now_utc_ms();

        Ok(Self {
            clock,
            config,
            rules,
            state: DaemonState::Disarmed,
            next_session_id: 1,
            next_generation: 1,
            system_locked: false,
            system_suspended: false,
            suggested_unknown_keys: HashSet::new(),
            last_reconcile_mono_ms: initial_mono_ms,
            last_reconcile_utc_ms: initial_utc_ms,
        })
    }

    pub fn state(&self) -> &DaemonState {
        &self.state
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub fn rules(&self) -> &DetectionRules {
        &self.rules
    }

    pub fn active_session(&self) -> Option<&ActiveSession> {
        match &self.state {
            DaemonState::Recording(s) => Some(s),
            _ => None,
        }
    }

    pub fn paused_session(&self) -> Option<&PausedSession> {
        match &self.state {
            DaemonState::Paused(s) => Some(s),
            _ => None,
        }
    }

    pub fn next_session_id(&self) -> u64 {
        self.next_session_id
    }

    /// Garante que o contador de sessões nunca reinicie abaixo dos IDs já presentes no SQLite.
    pub fn seed_next_session_id(&mut self, next_id: u64) {
        self.next_session_id = self.next_session_id.max(next_id.max(1));
    }

    /// Atualiza configuração não-estrutural preservando estado, `session_id` e `run_no` atuais.
    pub fn update_config_preserving_session(
        &mut self,
        mut config: AppConfig,
    ) -> Result<(), ConfigError> {
        config.normalize();
        config.validate()?;
        self.config = config;
        self.rules = build_rules(&self.config);
        Ok(())
    }

    /// Confere se um callback de captura (vídeo, áudio ou miniatura) pertence à geração,
    /// foco, HWND e PID ativos no momento (seção 5).
    pub fn should_accept_capture_callback(
        &self,
        generation: u64,
        runtime: &ProcessRuntimeIdentity,
    ) -> bool {
        if self.system_locked || self.system_suspended {
            return false;
        }
        match &self.state {
            DaemonState::Recording(active) => {
                active.generation == generation && active.runtime.same_window(runtime)
            }
            _ => false,
        }
    }

    /// Atualiza a configuração com validação e revisão otimista (`expected_revision`).
    pub fn apply_config_patch(
        &mut self,
        expected_revision: u64,
        patch: ConfigPatch,
    ) -> Result<u64, ConfigError> {
        let new_rev = self.config.apply_patch(expected_revision, patch)?;
        self.rules = build_rules(&self.config);
        Ok(new_rev)
    }

    /// Processa um evento de controle ou foco e retorna todos os efeitos gerados na ordem exata.
    pub fn handle(&mut self, event: DaemonEvent) -> Vec<ActorEffect> {
        let mut effects = Vec::new();
        let prev_label = self.state.label();

        match event {
            DaemonEvent::Arm => self.handle_arm(),
            DaemonEvent::Disarm => self.handle_disarm(&mut effects),
            DaemonEvent::ScreenLocked => self.handle_screen_locked(&mut effects),
            DaemonEvent::ScreenUnlocked => {
                self.system_locked = false;
            }
            DaemonEvent::SystemSuspended => self.handle_system_suspended(&mut effects),
            DaemonEvent::SystemResumed => {
                self.system_suspended = false;
            }
            DaemonEvent::TrackedWindowMinimized => {
                if self.config.pause_when_minimized {
                    self.pause_active_if_recording(PauseReason::Minimized, false, &mut effects);
                }
            }
            DaemonEvent::SourceLost => {
                self.pause_active_if_recording(PauseReason::SourceLost, false, &mut effects)
            }
            DaemonEvent::MediaFault {
                kind,
                media_config_changed,
            } => self.handle_media_fault(kind, media_config_changed, &mut effects),
            DaemonEvent::ProcessExited {
                pid,
                process_creation_time_100ns,
            } => self.handle_process_exited(pid, process_creation_time_100ns, &mut effects),
            DaemonEvent::FirstIdrConfirmed { generation } => {
                if let DaemonState::Recording(active) = &mut self.state {
                    if active.generation == generation {
                        active.awaiting_idr = false;
                    }
                }
            }
            DaemonEvent::ConfirmUnknownGame {
                exe_key,
                display_name,
            } => {
                let rule = CatalogGameRule::new(&exe_key, display_name);
                if !rule.exe_key.is_empty() {
                    self.suggested_unknown_keys.remove(&rule.exe_key);
                    self.config.known_catalog.push(rule);
                    self.config.normalize();
                    self.rules = build_rules(&self.config);
                }
            }
            DaemonEvent::ForegroundChanged {
                snapshot,
                readiness,
            } => self.handle_foreground(snapshot, readiness, &mut effects),
            DaemonEvent::Reconcile {
                foreground,
                tracked_process_alive,
                readiness,
            } => self.handle_reconcile(foreground, tracked_process_alive, readiness, &mut effects),
            DaemonEvent::SaveLastRequested {
                duration_ms,
                request_key,
            } => self.handle_save_last_requested(
                duration_ms,
                request_key,
                self.clock.now_qpc(),
                &mut effects,
            ),
        }

        let new_label = self.state.label();
        if prev_label != new_label {
            effects.push(ActorEffect::StateChanged {
                from: prev_label,
                to: new_label,
            });
        }

        effects
    }

    fn handle_arm(&mut self) {
        if matches!(self.state, DaemonState::Disarmed) {
            self.rules = build_rules(&self.config);
            self.state = DaemonState::Armed;
        }
    }

    pub(crate) fn handle_save_last_requested(
        &self,
        duration_ms: u64,
        request_key: String,
        click_qpc: i64,
        effects: &mut Vec<ActorEffect>,
    ) {
        if duration_ms == 0 || request_key.trim().is_empty() {
            return;
        }
        match &self.state {
            DaemonState::Recording(active) => {
                let t_click_100ns = active.clock.relative_100ns(click_qpc).unwrap_or(0).max(0);
                let out_ms = (hns_to_ms_floor(t_click_100ns).max(1)) as u64;
                let in_ms = out_ms.saturating_sub(duration_ms);
                effects.push(ActorEffect::ReserveSaveLast {
                    session_id: active.session_id,
                    run_no: active.run_no,
                    generation: active.generation,
                    game_name: active.identity.display_name.clone(),
                    t_click_100ns,
                    in_ms,
                    out_ms,
                    request_key,
                    session_paused: false,
                });
            }
            DaemonState::Paused(paused) => {
                let t_click_100ns = paused
                    .clock
                    .relative_100ns_from_absolute_hns(paused.paused_at_100ns)
                    .unwrap_or(0)
                    .max(0);
                let out_ms = (hns_to_ms_floor(t_click_100ns).max(1)) as u64;
                let in_ms = out_ms.saturating_sub(duration_ms);
                effects.push(ActorEffect::ReserveSaveLast {
                    session_id: paused.session_id,
                    run_no: paused.run_no,
                    generation: paused.invalidated_generation,
                    game_name: paused.identity.display_name.clone(),
                    t_click_100ns,
                    in_ms,
                    out_ms,
                    request_key,
                    session_paused: true,
                });
            }
            _ => {}
        }
    }

    fn handle_disarm(&mut self, effects: &mut Vec<ActorEffect>) {
        let now_utc = self.clock.now_utc_ms();
        match std::mem::replace(&mut self.state, DaemonState::Disarmed) {
            DaemonState::Recording(active) => {
                let paused_rel_ms = active
                    .clock
                    .relative_ms(self.clock.now_qpc())
                    .unwrap_or(0)
                    .max(0);
                effects.push(ActorEffect::InvalidateGeneration {
                    session_id: active.session_id,
                    generation: active.generation,
                    reason: PauseReason::FocusLost,
                });
                effects.push(ActorEffect::SealSafeSegment {
                    session_id: active.session_id,
                    run_no: active.run_no,
                    paused_rel_ms,
                    reason: PauseReason::FocusLost,
                });
                effects.push(ActorEffect::CloseSession {
                    session_id: active.session_id,
                    reason: SessionEndReason::Disarmed,
                    ended_utc_ms: now_utc,
                });
            }
            DaemonState::Paused(paused) => {
                effects.push(ActorEffect::CloseSession {
                    session_id: paused.session_id,
                    reason: SessionEndReason::Disarmed,
                    ended_utc_ms: now_utc,
                });
            }
            DaemonState::Disarmed | DaemonState::Armed | DaemonState::Candidate(_) => {}
        }
    }

    fn handle_screen_locked(&mut self, effects: &mut Vec<ActorEffect>) {
        self.system_locked = true;
        if matches!(self.state, DaemonState::Recording(_)) {
            self.pause_active_if_recording(PauseReason::ScreenLocked, false, effects);
        } else if matches!(self.state, DaemonState::Candidate(_)) {
            self.state = DaemonState::Armed;
        } else if let DaemonState::Paused(paused) = &mut self.state {
            // Limpa eventual candidato de troca B ao bloquear a tela.
            paused.pending_switch = None;
        }
    }

    fn handle_system_suspended(&mut self, effects: &mut Vec<ActorEffect>) {
        self.system_suspended = true;
        if matches!(self.state, DaemonState::Recording(_)) {
            self.pause_active_if_recording(PauseReason::SystemSuspended, false, effects);
        } else if matches!(self.state, DaemonState::Candidate(_)) {
            self.state = DaemonState::Armed;
        } else if let DaemonState::Paused(paused) = &mut self.state {
            paused.pending_switch = None;
        }
    }

    fn handle_media_fault(
        &mut self,
        kind: MediaFaultKind,
        media_config_changed: bool,
        effects: &mut Vec<ActorEffect>,
    ) {
        let session_id = match &self.state {
            DaemonState::Recording(s) => Some(s.session_id),
            DaemonState::Paused(s) => Some(s.session_id),
            _ => None,
        };
        let pause_reason = match kind {
            MediaFaultKind::DeviceLost => PauseReason::DeviceLost,
            MediaFaultKind::DiskError => PauseReason::DiskError,
            MediaFaultKind::ProtectedContent => PauseReason::ProtectedContent,
            MediaFaultKind::StoragePressure => PauseReason::StoragePressure,
            MediaFaultKind::WgcUnavailable
            | MediaFaultKind::EncoderUnavailable
            | MediaFaultKind::AudioUnavailable => PauseReason::SourceLost,
        };

        self.pause_active_if_recording(pause_reason, media_config_changed, effects);
        if let DaemonState::Paused(paused) = &mut self.state {
            if media_config_changed {
                paused.requires_new_session_on_resume = true;
            }
        }
        effects.push(ActorEffect::Fault { session_id, kind });
    }

    fn handle_process_exited(
        &mut self,
        pid: u32,
        process_creation_time_100ns: u64,
        effects: &mut Vec<ActorEffect>,
    ) {
        let matches_pid = |rt: &ProcessRuntimeIdentity| {
            rt.pid == pid && rt.process_creation_time_100ns == process_creation_time_100ns
        };
        let now_utc = self.clock.now_utc_ms();

        match &self.state {
            DaemonState::Recording(active) if matches_pid(&active.runtime) => {
                let active = match std::mem::replace(&mut self.state, DaemonState::Armed) {
                    DaemonState::Recording(s) => s,
                    _ => unreachable!(),
                };
                let paused_rel_ms = active
                    .clock
                    .relative_ms(self.clock.now_qpc())
                    .unwrap_or(0)
                    .max(0);
                effects.push(ActorEffect::InvalidateGeneration {
                    session_id: active.session_id,
                    generation: active.generation,
                    reason: PauseReason::SourceLost,
                });
                effects.push(ActorEffect::SealSafeSegment {
                    session_id: active.session_id,
                    run_no: active.run_no,
                    paused_rel_ms,
                    reason: PauseReason::SourceLost,
                });
                effects.push(ActorEffect::CloseSession {
                    session_id: active.session_id,
                    reason: SessionEndReason::ProcessExited,
                    ended_utc_ms: now_utc,
                });
            }
            DaemonState::Paused(paused) if matches_pid(&paused.runtime) => {
                let paused = match std::mem::replace(&mut self.state, DaemonState::Armed) {
                    DaemonState::Paused(s) => s,
                    _ => unreachable!(),
                };
                effects.push(ActorEffect::CloseSession {
                    session_id: paused.session_id,
                    reason: SessionEndReason::ProcessExited,
                    ended_utc_ms: now_utc,
                });
                if let Some(pending) = paused.pending_switch {
                    self.state = DaemonState::Candidate(pending);
                }
            }
            DaemonState::Candidate(cand) if matches_pid(&cand.runtime) => {
                self.state = DaemonState::Armed;
            }
            _ => {}
        }
    }

    fn handle_reconcile(
        &mut self,
        foreground: Option<ForegroundWindowSnapshot>,
        tracked_process_alive: bool,
        readiness: CaptureReadiness,
        effects: &mut Vec<ActorEffect>,
    ) {
        let now_mono_ms = self.clock.now_monotonic_ms();
        let now_utc_ms = self.clock.now_utc_ms();
        if let Some(drift_ms) = detect_utc_jump_ms(
            self.last_reconcile_mono_ms,
            now_mono_ms,
            self.last_reconcile_utc_ms,
            now_utc_ms,
            UTC_JUMP_THRESHOLD_MS,
        ) {
            effects.push(ActorEffect::UtcJumpDetected { drift_ms });
        }
        self.last_reconcile_mono_ms = now_mono_ms;
        self.last_reconcile_utc_ms = now_utc_ms;

        if matches!(self.state, DaemonState::Disarmed) {
            return;
        }

        // 1. Se o processo monitorado morreu, encerrar a sessão imediatamente.
        if !tracked_process_alive {
            if let Some((pid, created)) = match &self.state {
                DaemonState::Recording(s) => {
                    Some((s.runtime.pid, s.runtime.process_creation_time_100ns))
                }
                DaemonState::Paused(s) => {
                    Some((s.runtime.pid, s.runtime.process_creation_time_100ns))
                }
                DaemonState::Candidate(c) => {
                    Some((c.runtime.pid, c.runtime.process_creation_time_100ns))
                }
                _ => None,
            } {
                self.handle_process_exited(pid, created, effects);
            }
        }

        // 2. Verificar prazo de liberação de pools/encoders ociosos em Paused (10 s padrão).
        self.check_pause_resource_release(effects);

        // 3. Reavaliar foco atual (inclui promoção de Candidate após 750 ms ou switch A → B).
        if let Some(snapshot) = foreground {
            self.handle_foreground(snapshot, readiness, effects);
        } else if matches!(self.state, DaemonState::Recording(_)) {
            if self.config.pause_on_focus_loss {
                self.pause_active_if_recording(PauseReason::FocusLost, false, effects);
            }
        } else if matches!(self.state, DaemonState::Candidate(_)) {
            self.state = DaemonState::Armed;
        } else if let DaemonState::Paused(paused) = &mut self.state {
            // Sem janela em foco não há estabilidade contínua de um novo jogo.
            paused.pending_switch = None;
        }

        self.check_pause_resource_release(effects);
    }

    fn handle_foreground(
        &mut self,
        mut snapshot: ForegroundWindowSnapshot,
        readiness: CaptureReadiness,
        effects: &mut Vec<ActorEffect>,
    ) {
        if matches!(self.state, DaemonState::Disarmed) {
            return;
        }

        // Reflete bloqueio/suspensão conhecidos no ator sobre a avaliação da janela.
        if self.system_locked {
            snapshot.is_screen_locked = true;
        }
        if self.system_suspended {
            snapshot.is_system_suspended = true;
        }

        // Proteção contra PID reciclado: mesmo PID com creation_time diferente encerra sessão antiga.
        self.evict_if_recycled_pid(&snapshot.runtime, effects);

        let now_100ns = self.clock.now_100ns();
        let decision = self.rules.evaluate(&snapshot);

        match decision {
            DetectionDecision::Rejected(veto) => {
                let pause_reason = match veto {
                    VetoReason::Minimized => Some(PauseReason::Minimized),
                    VetoReason::ScreenLocked => Some(PauseReason::ScreenLocked),
                    VetoReason::SystemSuspended => Some(PauseReason::SystemSuspended),
                    VetoReason::WgcUnavailable => Some(PauseReason::SourceLost),
                    _ => None,
                };
                if let DaemonState::Recording(ref active) = self.state {
                    let should_pause = match pause_reason {
                        Some(PauseReason::ScreenLocked)
                        | Some(PauseReason::SystemSuspended)
                        | Some(PauseReason::SourceLost) => true,
                        Some(PauseReason::Minimized) => {
                            if active.runtime.same_window(&snapshot.runtime) {
                                self.config.pause_when_minimized
                            } else {
                                self.config.pause_on_focus_loss
                            }
                        }
                        _ => self.config.pause_on_focus_loss,
                    };
                    if should_pause {
                        let effective_reason = match pause_reason {
                            Some(PauseReason::Minimized)
                                if !active.runtime.same_window(&snapshot.runtime) =>
                            {
                                PauseReason::FocusLost
                            }
                            Some(r) => r,
                            None => PauseReason::FocusLost,
                        };
                        self.pause_active_if_recording(effective_reason, false, effects);
                    }
                } else if matches!(self.state, DaemonState::Candidate(_)) {
                    self.state = DaemonState::Armed;
                } else if let DaemonState::Paused(paused) = &mut self.state {
                    paused.pending_switch = None;
                }
            }

            DetectionDecision::SuggestConfirmation {
                identity,
                geometry,
                has_graphics_dll,
                has_audio_activity,
                module_probe_neutral,
            } => {
                // Nunca gravar jogo desconhecido antes da confirmação; só pausar A se configurado.
                if matches!(self.state, DaemonState::Recording(_)) {
                    if self.config.pause_on_focus_loss {
                        self.pause_active_if_recording(PauseReason::FocusLost, false, effects);
                    }
                } else if matches!(self.state, DaemonState::Candidate(_)) {
                    self.state = DaemonState::Armed;
                } else if let DaemonState::Paused(paused) = &mut self.state {
                    paused.pending_switch = None;
                }

                if self.suggested_unknown_keys.insert(identity.exe_key.clone()) {
                    effects.push(ActorEffect::SuggestUnknownGame {
                        identity,
                        geometry,
                        has_graphics_dll,
                        has_audio_activity,
                        module_probe_neutral,
                    });
                }
            }

            DetectionDecision::Authorized {
                identity,
                source,
                geometry,
                ultrawide_crop,
            } => {
                let candidate_now = CandidateTarget {
                    runtime: snapshot.runtime,
                    identity,
                    source,
                    geometry,
                    ultrawide_crop,
                    first_seen_100ns: now_100ns,
                    last_seen_100ns: now_100ns,
                };
                self.handle_authorized_foreground(candidate_now, readiness, effects);
            }
        }

        self.check_pause_resource_release(effects);
    }

    fn handle_authorized_foreground(
        &mut self,
        incoming: CandidateTarget,
        readiness: CaptureReadiness,
        effects: &mut Vec<ActorEffect>,
    ) {
        let now_100ns = self.clock.now_100ns();
        let stability_100ns = (self.config.stability_ms as i64).saturating_mul(HNS_PER_MS);

        match self.state.clone() {
            DaemonState::Disarmed => {}

            DaemonState::Armed => {
                self.state = DaemonState::Candidate(incoming);
            }

            DaemonState::Candidate(existing) => {
                if existing.runtime.same_window(&incoming.runtime)
                    && existing.identity.exe_key == incoming.identity.exe_key
                {
                    let elapsed = now_100ns.saturating_sub(existing.first_seen_100ns);
                    let mut updated = existing.clone();
                    updated.last_seen_100ns = now_100ns;
                    updated.identity.display_name = incoming.identity.display_name;
                    updated.geometry = incoming.geometry;
                    updated.ultrawide_crop = incoming.ultrawide_crop;

                    if elapsed >= stability_100ns {
                        self.promote_candidate_to_new_session(updated, readiness, effects);
                    } else {
                        self.state = DaemonState::Candidate(updated);
                    }
                } else {
                    // Novo alvo ou novo HWND reinicia janela de estabilidade de 750 ms.
                    self.state = DaemonState::Candidate(incoming);
                }
            }

            DaemonState::Recording(active) => {
                if active.runtime.same_window(&incoming.runtime)
                    && active.identity.exe_key == incoming.identity.exe_key
                {
                    // Mesmo jogo e janela. Uma edição do catálogo não reinicia a captura.
                    let mut updated = active.clone();
                    updated.identity.display_name = incoming.identity.display_name;
                    updated.geometry = incoming.geometry;
                    updated.ultrawide_crop = incoming.ultrawide_crop;
                    self.state = DaemonState::Recording(updated);
                } else if active.runtime.same_process(&incoming.runtime)
                    && active.identity.exe_key == incoming.identity.exe_key
                {
                    // Mesmo processo mas HWND mudou: invalida geração, pausa e revalida retomada.
                    self.pause_active_if_recording(PauseReason::FocusLost, false, effects);
                    self.try_resume_paused_session(incoming, readiness, effects);
                } else {
                    // Outro jogo B tomou o foco: invalida geração de A imediatamente, pausa A
                    // e inicia estabilidade de 750 ms para confirmar troca A → B.
                    self.pause_active_if_recording(PauseReason::FocusLost, false, effects);
                    if let DaemonState::Paused(paused) = &mut self.state {
                        paused.pending_switch = Some(incoming);
                    }
                }
            }

            DaemonState::Paused(paused) => {
                if paused.runtime.same_process(&incoming.runtime)
                    && paused.identity.exe_key == incoming.identity.exe_key
                {
                    // A retornou com o mesmo processo vivo (mesmo após 10 s ou 5 min).
                    self.try_resume_paused_session(incoming, readiness, effects);
                } else {
                    // Outro jogo autorizado B está em foco enquanto A está pausado.
                    let mut next_paused = paused.clone();
                    let next_pending = match &paused.pending_switch {
                        Some(prev_b)
                            if prev_b.runtime.same_window(&incoming.runtime)
                                && prev_b.identity.exe_key == incoming.identity.exe_key =>
                        {
                            let mut updated = prev_b.clone();
                            updated.last_seen_100ns = now_100ns;
                            updated.geometry = incoming.geometry;
                            updated.ultrawide_crop = incoming.ultrawide_crop;
                            updated
                        }
                        _ => incoming,
                    };

                    let elapsed = now_100ns.saturating_sub(next_pending.first_seen_100ns);
                    if elapsed >= stability_100ns {
                        // B confirmado! Drenar e fechar sessão A com motivo `Switch`,
                        // depois criar sessão nova para B (seção 5).
                        if let Some(fault) = readiness.first_failure() {
                            effects.push(ActorEffect::Fault {
                                session_id: Some(paused.session_id),
                                kind: fault,
                            });
                            next_paused.pending_switch = Some(next_pending);
                            self.state = DaemonState::Paused(next_paused);
                            return;
                        }

                        effects.push(ActorEffect::CloseSession {
                            session_id: paused.session_id,
                            reason: SessionEndReason::Switch,
                            ended_utc_ms: self.clock.now_utc_ms(),
                        });
                        self.promote_candidate_to_new_session(next_pending, readiness, effects);
                    } else {
                        next_paused.pending_switch = Some(next_pending);
                        self.state = DaemonState::Paused(next_paused);
                    }
                }
            }
        }
    }

    fn promote_candidate_to_new_session(
        &mut self,
        candidate: CandidateTarget,
        readiness: CaptureReadiness,
        effects: &mut Vec<ActorEffect>,
    ) {
        if let Some(fault) = readiness.first_failure() {
            effects.push(ActorEffect::Fault {
                session_id: None,
                kind: fault,
            });
            self.state = DaemonState::Armed;
            return;
        }

        let session_clock = match self.clock.start_session_clock() {
            Ok(c) => c,
            Err(_) => {
                effects.push(ActorEffect::Fault {
                    session_id: None,
                    kind: MediaFaultKind::DeviceLost,
                });
                self.state = DaemonState::Armed;
                return;
            }
        };

        let session_id = self.next_session_id;
        self.next_session_id = self.next_session_id.saturating_add(1);
        let generation = self.next_generation;
        self.next_generation = self.next_generation.saturating_add(1);

        let active = ActiveSession {
            session_id,
            run_no: 0,
            generation,
            runtime: candidate.runtime,
            identity: candidate.identity.clone(),
            source: candidate.source,
            geometry: candidate.geometry,
            ultrawide_crop: candidate.ultrawide_crop,
            clock: session_clock.clone(),
            awaiting_idr: true,
            last_break_reason: BreakReason::Initial,
        };

        effects.push(ActorEffect::StartSession {
            session_id,
            run_no: 0,
            generation,
            runtime: active.runtime,
            identity: candidate.identity,
            started_utc_ms: session_clock.started_utc_ms,
            qpc_origin: session_clock.qpc_origin,
            qpc_frequency: session_clock.qpc_frequency,
            geometry: active.geometry,
            ultrawide_crop: active.ultrawide_crop,
            break_reason: BreakReason::Initial,
        });

        self.state = DaemonState::Recording(active);
    }

    fn try_resume_paused_session(
        &mut self,
        incoming: CandidateTarget,
        readiness: CaptureReadiness,
        effects: &mut Vec<ActorEffect>,
    ) {
        let paused = match &self.state {
            DaemonState::Paused(p) => p.clone(),
            _ => return,
        };

        if let Some(fault) = readiness.first_failure() {
            effects.push(ActorEffect::Fault {
                session_id: Some(paused.session_id),
                kind: fault,
            });
            return;
        }

        // Se a configuração de mídia mudou durante a falha, fechar e iniciar nova sessão (seção 5).
        if paused.requires_new_session_on_resume {
            effects.push(ActorEffect::CloseSession {
                session_id: paused.session_id,
                reason: SessionEndReason::MediaConfigChanged,
                ended_utc_ms: self.clock.now_utc_ms(),
            });
            self.promote_candidate_to_new_session(incoming, readiness, effects);
            return;
        }

        let hwnd_changed = paused.runtime.hwnd != incoming.runtime.hwnd;
        let gap_start_ms = paused
            .clock
            .relative_100ns_from_absolute_hns(paused.paused_at_100ns)
            .map(hns_to_ms_floor)
            .unwrap_or(0)
            .max(0);
        let gap_end_ms = paused
            .clock
            .relative_ms(self.clock.now_qpc())
            .unwrap_or(gap_start_ms)
            .max(gap_start_ms);

        let new_run_no = paused.run_no.saturating_add(1);
        let new_generation = self.next_generation;
        self.next_generation = self.next_generation.saturating_add(1);
        let break_reason = paused.pause_reason.break_reason_on_resume();
        let recreate_device =
            paused.pause_reason.requires_device_recreate() || paused.resources_released;

        let active = ActiveSession {
            session_id: paused.session_id,
            run_no: new_run_no,
            generation: new_generation,
            runtime: incoming.runtime,
            identity: paused.identity,
            source: incoming.source,
            geometry: incoming.geometry,
            ultrawide_crop: incoming.ultrawide_crop,
            clock: paused.clock,
            awaiting_idr: true,
            last_break_reason: break_reason,
        };

        effects.push(ActorEffect::ResumeSession {
            session_id: active.session_id,
            run_no: new_run_no,
            generation: new_generation,
            runtime: active.runtime,
            gap_start_ms,
            gap_end_ms,
            break_reason,
            hwnd_changed,
            reacquired_resources: paused.resources_released,
            recreate_device,
            geometry: active.geometry,
            ultrawide_crop: active.ultrawide_crop,
        });

        self.state = DaemonState::Recording(active);
    }

    fn pause_active_if_recording(
        &mut self,
        reason: PauseReason,
        requires_new_session_on_resume: bool,
        effects: &mut Vec<ActorEffect>,
    ) {
        let active = match &self.state {
            DaemonState::Recording(s) => s.clone(),
            _ => return,
        };

        let now_100ns = self.clock.now_100ns();
        let paused_rel_ms = active
            .clock
            .relative_ms(self.clock.now_qpc())
            .unwrap_or(0)
            .max(0);

        effects.push(ActorEffect::InvalidateGeneration {
            session_id: active.session_id,
            generation: active.generation,
            reason,
        });
        effects.push(ActorEffect::SealSafeSegment {
            session_id: active.session_id,
            run_no: active.run_no,
            paused_rel_ms,
            reason,
        });

        self.state = DaemonState::Paused(PausedSession {
            session_id: active.session_id,
            run_no: active.run_no,
            invalidated_generation: active.generation,
            runtime: active.runtime,
            identity: active.identity,
            source: active.source,
            geometry: active.geometry,
            ultrawide_crop: active.ultrawide_crop,
            clock: active.clock,
            paused_at_100ns: now_100ns,
            pause_reason: reason,
            resources_released: false,
            requires_new_session_on_resume,
            pending_switch: None,
        });
    }

    fn check_pause_resource_release(&mut self, effects: &mut Vec<ActorEffect>) {
        if let DaemonState::Paused(paused) = &mut self.state {
            if paused.resources_released {
                return;
            }
            let now_100ns = self.clock.now_100ns();
            let elapsed_100ns = now_100ns.saturating_sub(paused.paused_at_100ns);
            let timeout_100ns =
                (self.config.pause_resource_release_ms as i64).saturating_mul(HNS_PER_MS);
            if elapsed_100ns >= timeout_100ns {
                paused.resources_released = true;
                effects.push(ActorEffect::ReleaseIdlePools {
                    session_id: paused.session_id,
                    paused_duration_ms: hns_to_ms_floor(elapsed_100ns),
                });
            }
        }
    }

    fn evict_if_recycled_pid(
        &mut self,
        incoming: &ProcessRuntimeIdentity,
        effects: &mut Vec<ActorEffect>,
    ) {
        let recycled_target = match &self.state {
            DaemonState::Recording(active) if incoming.is_recycled_pid_of(&active.runtime) => {
                Some((
                    active.runtime.pid,
                    active.runtime.process_creation_time_100ns,
                ))
            }
            DaemonState::Paused(paused) if incoming.is_recycled_pid_of(&paused.runtime) => Some((
                paused.runtime.pid,
                paused.runtime.process_creation_time_100ns,
            )),
            DaemonState::Candidate(cand) if incoming.is_recycled_pid_of(&cand.runtime) => {
                Some((cand.runtime.pid, cand.runtime.process_creation_time_100ns))
            }
            _ => None,
        };

        if let Some((old_pid, old_creation)) = recycled_target {
            self.handle_process_exited(old_pid, old_creation, effects);
        }
    }
}

fn build_rules(config: &AppConfig) -> DetectionRules {
    DetectionRules::new(
        config.strict_mode,
        config.ultrawide_16_9_crop,
        &config.allowlist,
        &config.blocklist,
        &config.known_catalog,
    )
}
