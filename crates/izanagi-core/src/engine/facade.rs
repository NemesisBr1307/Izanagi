use crate::audio::microphone::ActiveMicTelemetry;
use crate::engine::actor::{BreakReason, PauseReason};
use crate::engine::clock::{Clock, SystemClock};
use crate::engine::config::{AppConfig, ConfigError, ConfigPatch, GB_DECIMAL};
use crate::engine::export_ops::{
    apply_suggested_game_action, cancel_export_job, check_buffer_root_swap_blockers,
    execute_queued_export_job, filter_candidate_segments_for_plan,
    finalize_save_last_with_open_tail, segments_to_remux_sources,
    select_ready_segment_ids_for_save_last, OptionalService, PlannedExportSummary,
    SessionMediaLayoutInfo, SessionSegmentMedia, SuggestedGameAction, SuggestedGameInfo,
    ThumbnailDescriptor,
};
use crate::media::{
    plan_remux_selection, publish_sealed_five_track_segment, AudioFragmentSegmenter,
    MultiRunStrategy, RemuxError, VideoAssemblerConfig, VideoFragmentAssembler,
};
use crate::platform::autostart::{
    query_autostart_status, set_autostart_enabled, AutostartError, AutostartStatus,
};
use crate::platform::shortcuts::{validate_shortcut_bindings, ShortcutBinding};
use crate::sources::{AudioFeedEvent, AudioFeedSource, VideoFrameSource, VideoSourceEvent};
use crate::store::index::{
    CreateExportPlanParams, CreateSaveLastParams, ExportMode, ExportOutcomeRecord, ExportRecord,
    GameRecord, NewSessionParams, SessionDbState, StoreError, StoreIndex, ThumbnailCursor,
    TimelineCursor, TimelinePage,
};
use crate::store::retention::{
    MaintenanceReport, OsVolumeSpaceProvider, RetentionEngine, VolumeSpaceProvider,
    DEFAULT_PLAN_TTL_MS,
};
use crate::store::writer::{
    ManagedBufferRoot, SegmentWriter, ThumbnailPayload, MAX_FRAGMENT_BYTES,
};
use crate::{
    generate_request_key_hex, generate_uuid_v4, DISCORD_RPC_COMPILED, DRIVE_COMPILED,
    PROTOCOL_VERSION,
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Capacidade rígida da fila limitada de comandos do núcleo (`sync_channel(64)` com `try_send`).
pub const COMMAND_QUEUE_CAPACITY: usize = 64;
/// Capacidade da fila assíncrona não-bloqueante para entrega ao `EventSink`.
pub const EVENT_DISPATCH_QUEUE_CAPACITY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishResult {
    Published,
    Dropped,
    Closed,
}

/// Eventos de domínio emitidos pelo núcleo sem acoplamento a Tauri, WebView ou IPC legado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CoreEvent {
    StatusChanged {
        recording_active: bool,
        session_state: Option<String>,
        active_game_name: Option<String>,
        storage_generation: u64,
    },
    SessionStateChanged {
        session_id: i64,
        state: String,
        run_no: u32,
    },
    SegmentPublished {
        session_id: i64,
        segment_id: i64,
        seq: u32,
        run_no: u32,
        start_ms: u64,
        end_ms: u64,
        thumbnails_written: usize,
    },
    ConfigUpdated {
        revision: u64,
        storage_generation: u64,
    },
    StorageChanged {
        storage_generation: u64,
        buffer_root: PathBuf,
        free_volume_bytes: u64,
    },
    ExportUpdated {
        export_id: i64,
        state: String,
    },
    Diagnostic {
        message: String,
    },
    EngineStopped {
        storage_generation: u64,
    },
}

/// Consumidor não-bloqueante de eventos do núcleo.
pub trait EventSink: Send + Sync {
    fn try_publish(&self, event: CoreEvent) -> PublishResult;
}

/// Implementação nula padrão do `EventSink`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopEventSink;

impl EventSink for NoopEventSink {
    fn try_publish(&self, _event: CoreEvent) -> PublishResult {
        PublishResult::Published
    }
}

/// Erros tipados da fachada pública do `izanagi-core`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum CoreError {
    QueueFull {
        capacity: usize,
    },
    ShutdownInProgress,
    UnsupportedFeature {
        feature: String,
        message: String,
    },
    ConfigRevisionConflict {
        expected: u64,
        actual: u64,
    },
    ShortcutConflict {
        label: String,
        reason: String,
    },
    BufferSwapConflict {
        active_export_ids: Vec<i64>,
        message: String,
    },
    BufferSwapInProgress,
    InvalidRequest {
        message: String,
    },
    InvalidState {
        message: String,
    },
    NotFound {
        message: String,
    },
    Expired {
        message: String,
    },
    Storage {
        message: String,
    },
    Remux {
        message: String,
    },
    Platform {
        message: String,
    },
    Internal {
        message: String,
    },
}

impl CoreError {
    pub fn unsupported(feature: impl Into<String>, message: impl Into<String>) -> Self {
        Self::UnsupportedFeature {
            feature: feature.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull { capacity } => {
                write!(f, "fila de comandos do núcleo cheia (capacidade={capacity})")
            }
            Self::ShutdownInProgress => write!(f, "núcleo em encerramento"),
            Self::UnsupportedFeature { feature, message } => {
                write!(f, "recurso opcional `{feature}` indisponível: {message}")
            }
            Self::ConfigRevisionConflict { expected, actual } => write!(
                f,
                "conflito de revisão de configuração: esperado {expected}, atual {actual}"
            ),
            Self::ShortcutConflict { label, reason } => {
                write!(f, "conflito de atalho `{label}`: {reason}")
            }
            Self::BufferSwapConflict {
                active_export_ids,
                message,
            } => write!(
                f,
                "{message} (export_ids={active_export_ids:?})"
            ),
            Self::BufferSwapInProgress => {
                write!(f, "troca de buffer_root em andamento; tente novamente em instantes")
            }
            Self::InvalidRequest { message } => write!(f, "requisição inválida: {message}"),
            Self::InvalidState { message } => write!(f, "estado inválido: {message}"),
            Self::NotFound { message } => write!(f, "não encontrado: {message}"),
            Self::Expired { message } => write!(f, "expirado: {message}"),
            Self::Storage { message } => write!(f, "erro de armazenamento: {message}"),
            Self::Remux { message } => write!(f, "erro de remux: {message}"),
            Self::Platform { message } => write!(f, "erro de plataforma: {message}"),
            Self::Internal { message } => write!(f, "erro interno do núcleo: {message}"),
        }
    }
}

impl std::error::Error for CoreError {}

impl From<ConfigError> for CoreError {
    fn from(err: ConfigError) -> Self {
        match err {
            ConfigError::RevisionConflict { expected, actual } => {
                Self::ConfigRevisionConflict { expected, actual }
            }
            other => Self::InvalidRequest {
                message: other.to_string(),
            },
        }
    }
}

impl From<StoreError> for CoreError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::NotFound(m) => Self::NotFound { message: m },
            StoreError::Expired(m) => Self::Expired { message: m },
            StoreError::InvalidState(m) => Self::InvalidState { message: m },
            other => Self::Storage {
                message: other.to_string(),
            },
        }
    }
}

impl From<RemuxError> for CoreError {
    fn from(err: RemuxError) -> Self {
        match err {
            RemuxError::Expired(m) => Self::Expired { message: m },
            RemuxError::InvalidRange(m) => Self::InvalidRequest { message: m },
            RemuxError::IncompatibleMultiRun(m) => Self::InvalidState { message: m },
            RemuxError::OutputAlreadyExists(m) => Self::InvalidState { message: m },
            RemuxError::Cancelled => Self::InvalidState {
                message: err.to_string(),
            },
            other => Self::Remux {
                message: other.to_string(),
            },
        }
    }
}

impl From<AutostartError> for CoreError {
    fn from(err: AutostartError) -> Self {
        Self::Platform {
            message: err.to_string(),
        }
    }
}

/// Snapshot consistente de leitura rápida do estado do motor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub protocol_version: u32,
    pub config_revision: u64,
    pub recording_active: bool,
    pub active_plan_count: usize,
    pub active_export_ids: Vec<i64>,
    pub discord_rpc_compiled: bool,
    pub drive_compiled: bool,
    pub last_save_last_seconds: Option<u32>,
    pub capture_diagnostic: Option<String>,
    pub managed_bytes: u64,
    pub free_volume_bytes: u64,
    pub active_session_id: Option<i64>,
    pub active_game_name: Option<String>,
    pub active_session_state: Option<String>,
    pub pending_suggested_game: Option<SuggestedGameInfo>,
    pub ready_segments_count: u64,
    pub latest_segment_id: i64,
    pub storage_generation: u64,
    pub buffer_root: PathBuf,
    pub export_root: PathBuf,
}

/// Relatório devolvido por `IzanagiEngine::shutdown(self)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownReport {
    pub drained_commands: usize,
    pub closed_session_id: Option<i64>,
    pub released_plans: usize,
    pub dropped_events: u64,
    pub storage_generation: u64,
}

/// Opções de inicialização do `IzanagiEngine::start`.
pub struct EngineOptions {
    pub config_path: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub db_path: Option<PathBuf>,
    pub managed_root: Option<ManagedBufferRoot>,
    pub initial_config: Option<AppConfig>,
    pub clock: Option<Arc<dyn Clock>>,
    pub volume_provider: Option<Arc<dyn VolumeSpaceProvider>>,
    pub shortcuts: Vec<ShortcutBinding>,
    pub initial_free_volume_bytes: Option<u64>,
    /// Porta de pausa opcional para testes determinísticos de saturação de fila e shutdown.
    pub test_pause_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    /// Habilita o loop nativo de detecção/captura Windows (WGC + WASAPI + MFT) na casca de produção.
    /// Permanece `false` por padrão em testes unitários/simulados para manter determinismo total.
    pub enable_native_capture: bool,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            config_path: None,
            home_dir: None,
            db_path: None,
            managed_root: None,
            initial_config: None,
            clock: None,
            volume_provider: None,
            shortcuts: ShortcutBinding::default_mvp_bindings(),
            initial_free_volume_bytes: None,
            test_pause_gate: None,
            enable_native_capture: false,
        }
    }
}

/// Comandos tipados aceitos por `CoreHandle::submit`.
pub enum Command {
    GetSnapshot,
    ToggleRecording,
    SetRecordingActive {
        active: bool,
    },
    GetConfig,
    SetConfig {
        expected_revision: u64,
        patch: ConfigPatch,
    },
    UpdateShortcuts {
        bindings: Vec<ShortcutBinding>,
    },
    ResolveSuggestedGame {
        exe_key: String,
        display_name: String,
        action: SuggestedGameAction,
    },
    QueryTimeline {
        from_utc_ms: i64,
        to_utc_ms: i64,
        cursor: Option<TimelineCursor>,
        limit: usize,
    },
    ListThumbnails {
        session_id: i64,
        from_ms: u64,
        to_ms: u64,
        cursor: Option<ThumbnailCursor>,
        limit: usize,
    },
    GetSessionMediaLayout {
        session_id: i64,
    },
    ListExports {
        limit: usize,
    },
    CreateExportPlan {
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        segment_ids: Vec<i64>,
        ttl_ms: Option<u64>,
    },
    PlanExport {
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        strategy: MultiRunStrategy,
        request_key: Option<String>,
        ttl_ms: Option<u64>,
    },
    ConfirmExportPlan {
        plan_id: String,
        request_key: String,
        upload: bool,
    },
    CancelExport {
        export_id: i64,
    },
    StartSaveLast {
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        request_key: Option<String>,
        upload: bool,
    },
    SaveLast {
        seconds: u32,
        upload: bool,
    },
    ExecuteExport {
        export_id: i64,
        strategy: MultiRunStrategy,
    },
    ReleasePlan {
        export_id: i64,
    },
    ReleaseAllUnconfirmedPlans,
    RunRetentionMaintenance {
        pending_write_bytes: u64,
    },
    QueryAutostart {
        current_exe: Option<PathBuf>,
    },
    SetAutostart {
        enabled: bool,
        current_exe: Option<PathBuf>,
    },
    Voice {
        action: String,
    },
    ConnectService {
        service: OptionalService,
    },
    DisconnectService {
        service: OptionalService,
    },
    RetryUpload {
        export_id: i64,
    },
    /// Inicia uma sessão de gravação controlada por fontes simuladas (sem Tauri nem WGC real).
    StartSimulatedSession {
        exe_key: String,
        display_name: String,
        width: u32,
        height: u32,
        fps: u32,
        video: Box<dyn VideoFrameSource>,
        audio: Box<dyn AudioFeedSource>,
    },
    /// Drena pacotes disponíveis das fontes simuladas ativas e publica segmentos selados.
    PollSimulatedCapture,
    /// Pausa a sessão simulada atual selando o segmento aberto com segurança.
    PauseSimulatedSession {
        reason: PauseReason,
    },
    /// Retoma a sessão simulada pausada iniciando novo `run_no`.
    ResumeSimulatedSession {
        break_reason: BreakReason,
        video: Box<dyn VideoFrameSource>,
        audio: Box<dyn AudioFeedSource>,
    },
    /// Encerra a sessão simulada atual selando o segmento aberto e fechando a sessão no SQLite.
    StopSimulatedSession,
    /// Executa SaveLast sobre a sessão simulada (pinando segmentos prontos + snapshot de cauda aberta).
    TriggerSimulatedSaveLast {
        duration_ms: u64,
        request_key: Option<String>,
        local_path: String,
        mode: ExportMode,
        max_video_pts_90k: Option<u64>,
    },
}

/// Respostas tipadas retornadas via `ReplyReceiver`.
#[derive(Debug, Clone, PartialEq)]
pub enum CommandReply {
    Snapshot(Snapshot),
    RecordingToggled {
        recording_active: bool,
    },
    Config {
        config: AppConfig,
        shortcuts: Vec<ShortcutBinding>,
        games: Vec<GameRecord>,
        managed_bytes: u64,
        free_volume_bytes: u64,
    },
    ConfigUpdated {
        config: AppConfig,
        storage_generation: u64,
    },
    ShortcutsUpdated {
        bindings: Vec<ShortcutBinding>,
    },
    TimelinePage(TimelinePage),
    ThumbnailsPage {
        items: Vec<ThumbnailDescriptor>,
        next_cursor: Option<ThumbnailCursor>,
        has_more: bool,
    },
    SessionMediaLayout(SessionMediaLayoutInfo),
    ExportsList {
        items: Vec<ExportOutcomeRecord>,
    },
    ExportPlanCreated {
        export_id: i64,
        plan_id: String,
        request_key: String,
    },
    ExportPlanned(PlannedExportSummary),
    ExportPlanConfirmed {
        export_id: i64,
        upload: bool,
    },
    ExportCancelled {
        export_id: i64,
        deleted_planning_row: bool,
        tail_snapshot_removed: bool,
    },
    SaveLastAccepted {
        seconds: u32,
        upload: bool,
    },
    SaveLastJobCreated {
        export_id: i64,
        request_key: String,
        pinned_segment_ids: Vec<i64>,
        tail_snapshot_path: Option<String>,
    },
    ExportCompleted {
        export_id: i64,
        output_paths: Vec<String>,
        actual_in_ms: u64,
        actual_out_ms: u64,
        total_output_bytes: u64,
        encoder_calls: u64,
    },
    PlanReleased {
        export_id: i64,
        deleted: bool,
    },
    AllUnconfirmedPlansReleased {
        deleted_count: usize,
    },
    RetentionMaintenance(MaintenanceReport),
    Autostart(AutostartStatus),
    SimulatedSessionStarted {
        session_id: i64,
        run_no: u32,
    },
    SimulatedCapturePolled {
        published_segment_ids: Vec<i64>,
    },
    SimulatedSessionPaused {
        session_id: i64,
        sealed_segment_id: Option<i64>,
    },
    SimulatedSessionResumed {
        session_id: i64,
        run_no: u32,
    },
    SimulatedSessionStopped {
        session_id: i64,
        sealed_segment_id: Option<i64>,
    },
}

/// Receptor de resposta única para um comando submetido em `CoreHandle::submit`.
pub struct ReplyReceiver {
    rx: mpsc::Receiver<Result<CommandReply, CoreError>>,
}

impl ReplyReceiver {
    pub fn recv(self) -> Result<CommandReply, CoreError> {
        self.rx.recv().map_err(|_| CoreError::ShutdownInProgress)?
    }

    pub fn recv_timeout(self, timeout: Duration) -> Result<CommandReply, CoreError> {
        self.rx.recv_timeout(timeout).map_err(|err| match err {
            RecvTimeoutError::Timeout => CoreError::Internal {
                message: "timeout aguardando resposta do núcleo".to_string(),
            },
            RecvTimeoutError::Disconnected => CoreError::ShutdownInProgress,
        })?
    }
}

#[derive(Clone)]
struct MediaReaderBinding {
    storage_generation: u64,
    db_path: Option<PathBuf>,
    managed_root: Option<ManagedBufferRoot>,
}

/// Leitor independente de mídia e metadados (`init.mp4`, `.m4s`, miniaturas JPEG e timeline).
/// Nunca bloqueia a fila de comandos nem segura o mutex de escrita do motor durante leitura em disco.
#[derive(Clone)]
pub struct MediaReader {
    binding: Arc<RwLock<MediaReaderBinding>>,
}

impl MediaReader {
    pub fn storage_generation(&self) -> u64 {
        self.binding
            .read()
            .map(|b| b.storage_generation)
            .unwrap_or(0)
    }

    pub fn managed_root(&self) -> Option<ManagedBufferRoot> {
        self.binding
            .read()
            .ok()
            .and_then(|b| b.managed_root.clone())
    }

    /// Retorna `(storage_generation, db_path, managed_root)` para pools externos de leitura SQLite.
    pub fn binding_snapshot(
        &self,
    ) -> Result<(u64, Option<PathBuf>, Option<ManagedBufferRoot>), CoreError> {
        let b = self.snapshot_binding()?;
        Ok((b.storage_generation, b.db_path, b.managed_root))
    }

    fn snapshot_binding(&self) -> Result<MediaReaderBinding, CoreError> {
        self.binding
            .read()
            .map(|b| b.clone())
            .map_err(|_| CoreError::Internal {
                message: "lock do MediaReader corrompido".to_string(),
            })
    }

    fn open_ro_index(&self) -> Result<(StoreIndex, ManagedBufferRoot, u64), CoreError> {
        let binding = self.snapshot_binding()?;
        let db_path = binding.db_path.ok_or_else(|| CoreError::InvalidState {
            message: "índice SQLite indisponível no MediaReader".to_string(),
        })?;
        let root = binding.managed_root.ok_or_else(|| CoreError::InvalidState {
            message: "ManagedBufferRoot indisponível no MediaReader".to_string(),
        })?;
        let index = StoreIndex::open_read_only(&db_path)?;
        Ok((index, root, binding.storage_generation))
    }

    pub fn query_timeline(
        &self,
        from_utc_ms: i64,
        to_utc_ms: i64,
        cursor: Option<TimelineCursor>,
        limit: usize,
    ) -> Result<TimelinePage, CoreError> {
        if to_utc_ms <= from_utc_ms {
            return Err(CoreError::InvalidRequest {
                message: "janela UTC inválida (to_utc_ms <= from_utc_ms)".to_string(),
            });
        }
        let (index, _, _) = self.open_ro_index()?;
        let eff_limit = if limit == 0 { 200 } else { limit };
        Ok(index.query_timeline_page(from_utc_ms, to_utc_ms, cursor, eff_limit)?)
    }

    pub fn list_thumbnails(
        &self,
        session_id: i64,
        from_ms: u64,
        to_ms: u64,
        cursor: Option<ThumbnailCursor>,
        limit: usize,
    ) -> Result<(Vec<ThumbnailDescriptor>, Option<ThumbnailCursor>, bool), CoreError> {
        if to_ms <= from_ms {
            return Err(CoreError::InvalidRequest {
                message: "intervalo inválido em list_thumbnails (to_ms <= from_ms)".to_string(),
            });
        }
        let (index, _, _) = self.open_ro_index()?;
        let eff_limit = if limit == 0 { 128 } else { limit };
        let (rows, next_cursor, has_more) =
            index.list_thumbnails_in_range(session_id, from_ms, to_ms, cursor, eff_limit)?;
        let items = rows
            .into_iter()
            .map(|t| ThumbnailDescriptor {
                thumbnail_id: t.thumbnail_id,
                segment_id: t.segment_id,
                session_id: t.session_id,
                timestamp_ms: t.timestamp_ms,
                width: t.width,
                height: t.height,
                size_bytes: t.size_bytes,
            })
            .collect();
        Ok((items, next_cursor, has_more))
    }

    /// Lê os bytes JPEG brutos de uma miniatura sem Base64 (pronto para streaming binário `izanagi://`).
    pub fn read_thumbnail_bytes(
        &self,
        thumbnail_id: i64,
    ) -> Result<Option<(ThumbnailDescriptor, Vec<u8>)>, CoreError> {
        let (index, default_root, _) = self.open_ro_index()?;
        let Some((thumb, session_root_path)) = index.get_thumbnail_for_preview(thumbnail_id)? else {
            return Ok(None);
        };
        drop(index);

        let root = if default_root.dir_string() == session_root_path {
            default_root
        } else {
            match ManagedBufferRoot::open_existing(Path::new(&session_root_path)) {
                Ok(r) => r,
                Err(_) => return Ok(None),
            }
        };
        let Ok(abs_path) = root.resolve_safe_rel_path(&thumb.rel_path) else {
            return Ok(None);
        };
        let Ok(bytes) = std::fs::read(&abs_path) else {
            return Ok(None);
        };
        let desc = ThumbnailDescriptor {
            thumbnail_id: thumb.thumbnail_id,
            segment_id: thumb.segment_id,
            session_id: thumb.session_id,
            timestamp_ms: thumb.timestamp_ms,
            width: thumb.width,
            height: thumb.height,
            size_bytes: thumb.size_bytes,
        };
        Ok(Some((desc, bytes)))
    }

    pub fn get_session_media_layout(
        &self,
        session_id: i64,
    ) -> Result<SessionMediaLayoutInfo, CoreError> {
        let (index, root, _) = self.open_ro_index()?;
        let session = index
            .get_session(session_id)?
            .ok_or_else(|| CoreError::NotFound {
                message: format!("sessão {session_id} não encontrada"),
            })?;
        let mut ready_segments = index.list_ready_segments_for_session(session_id)?;
        drop(index);

        let init_abs = root
            .resolve_safe_rel_path(&session.init_path)?
            .to_string_lossy()
            .into_owned();
        ready_segments.sort_by_key(|s| (s.run_no, s.seq, s.start_ms));

        let mut segments = Vec::with_capacity(ready_segments.len());
        for seg in ready_segments {
            if let Ok(abs) = root.resolve_safe_rel_path(&seg.rel_path) {
                segments.push(SessionSegmentMedia {
                    segment_id: seg.segment_id,
                    seq: seg.seq,
                    run_no: seg.run_no,
                    start_ms: seg.start_ms,
                    end_ms: seg.end_ms,
                    abs_path: abs.to_string_lossy().into_owned(),
                });
            }
        }
        Ok(SessionMediaLayoutInfo {
            session_id,
            init_abs_path: init_abs,
            width: session.width,
            height: session.height,
            segments,
        })
    }

    pub fn read_init_mp4_bytes(&self, session_id: i64) -> Result<Vec<u8>, CoreError> {
        let (index, root, _) = self.open_ro_index()?;
        let session = index
            .get_session(session_id)?
            .ok_or_else(|| CoreError::NotFound {
                message: format!("sessão {session_id} não encontrada"),
            })?;
        drop(index);
        let init_abs = root.resolve_safe_rel_path(&session.init_path)?;
        std::fs::read(&init_abs).map_err(|e| CoreError::Storage {
            message: format!("falha ao ler init.mp4: {e}"),
        })
    }

    pub fn read_segment_bytes(&self, segment_id: i64) -> Result<Vec<u8>, CoreError> {
        let (index, root, _) = self.open_ro_index()?;
        let seg = index
            .get_segment(segment_id)?
            .ok_or_else(|| CoreError::NotFound {
                message: format!("segmento {segment_id} não encontrado"),
            })?;
        drop(index);
        if seg.state != crate::store::index::SegmentDbState::Ready {
            return Err(CoreError::Expired {
                message: format!("segmento {segment_id} não está pronto"),
            });
        }
        let abs = root.resolve_safe_rel_path(&seg.rel_path)?;
        std::fs::read(&abs).map_err(|e| CoreError::Storage {
            message: format!("falha ao ler segmento {segment_id}: {e}"),
        })
    }

    pub fn read_segment_range(
        &self,
        segment_id: i64,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, CoreError> {
        let (index, root, _) = self.open_ro_index()?;
        let seg = index
            .get_segment(segment_id)?
            .ok_or_else(|| CoreError::NotFound {
                message: format!("segmento {segment_id} não encontrado"),
            })?;
        drop(index);
        if seg.state != crate::store::index::SegmentDbState::Ready {
            return Err(CoreError::Expired {
                message: format!("segmento {segment_id} não está pronto"),
            });
        }
        let abs = root.resolve_safe_rel_path(&seg.rel_path)?;
        let mut file = File::open(&abs).map_err(|e| CoreError::Storage {
            message: format!("falha ao abrir segmento {segment_id}: {e}"),
        })?;
        let file_len = file
            .metadata()
            .map_err(|e| CoreError::Storage {
                message: e.to_string(),
            })?
            .len();
        if offset >= file_len || len == 0 {
            return Ok(Vec::new());
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| CoreError::Storage {
                message: e.to_string(),
            })?;
        let to_read = (len as u64).min(file_len - offset) as usize;
        let mut buf = vec![0u8; to_read];
        file.read_exact(&mut buf).map_err(|e| CoreError::Storage {
            message: e.to_string(),
        })?;
        Ok(buf)
    }

    pub fn list_recent_exports(&self, limit: usize) -> Result<Vec<ExportOutcomeRecord>, CoreError> {
        let (index, _, _) = self.open_ro_index()?;
        let eff_limit = if limit == 0 { 50 } else { limit };
        Ok(index.list_recent_exports(eff_limit)?)
    }

    pub fn get_export_outcome(
        &self,
        export_id: i64,
    ) -> Result<Option<ExportOutcomeRecord>, CoreError> {
        let (index, _, _) = self.open_ro_index()?;
        Ok(index.get_export_outcome(export_id)?)
    }
}

struct EngineEnvelope {
    command: Command,
    reply_tx: SyncSender<Result<CommandReply, CoreError>>,
}

/// Alça clonável para interagir com o `IzanagiEngine` em qualquer thread.
#[derive(Clone)]
pub struct CoreHandle {
    cmd_tx: SyncSender<EngineEnvelope>,
    shutdown_flag: Arc<AtomicBool>,
    snapshot_cache: Arc<RwLock<Snapshot>>,
    media_reader: MediaReader,
    active_mic_telemetry: Arc<ActiveMicTelemetry>,
}

impl CoreHandle {
    pub fn snapshot(&self) -> Result<Snapshot, CoreError> {
        self.snapshot_cache
            .read()
            .map(|s| s.clone())
            .map_err(|_| CoreError::Internal {
                message: "cache de snapshot corrompido".to_string(),
            })
    }

    /// Submete um comando na fila limitada (`sync_channel(64)`) usando `try_send` (nunca bloqueia).
    pub fn submit(&self, command: Command) -> Result<ReplyReceiver, CoreError> {
        if self.shutdown_flag.load(Ordering::Acquire) {
            return Err(CoreError::ShutdownInProgress);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel::<Result<CommandReply, CoreError>>(1);
        match self.cmd_tx.try_send(EngineEnvelope { command, reply_tx }) {
            Ok(()) => Ok(ReplyReceiver { rx: reply_rx }),
            Err(TrySendError::Full(_)) => Err(CoreError::QueueFull {
                capacity: COMMAND_QUEUE_CAPACITY,
            }),
            Err(TrySendError::Disconnected(_)) => Err(CoreError::ShutdownInProgress),
        }
    }

    /// Envia um comando e aguarda a resposta com timeout explícito.
    pub fn call(&self, command: Command, timeout: Duration) -> Result<CommandReply, CoreError> {
        self.submit(command)?.recv_timeout(timeout)
    }

    pub fn media_reader(&self) -> MediaReader {
        self.media_reader.clone()
    }

    pub fn active_mic_telemetry(&self) -> Arc<ActiveMicTelemetry> {
        Arc::clone(&self.active_mic_telemetry)
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown_flag.load(Ordering::Acquire)
    }
}

struct EventDispatcher {
    tx: Option<SyncSender<CoreEvent>>,
    dropped: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl EventDispatcher {
    fn start(sink: Arc<dyn EventSink>) -> Result<Self, CoreError> {
        let (tx, rx) = mpsc::sync_channel::<CoreEvent>(EVENT_DISPATCH_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let worker_dropped = Arc::clone(&dropped);
        let handle = thread::Builder::new()
            .name("izanagi-core-events".to_string())
            .spawn(move || {
                while let Ok(event) = rx.recv() {
                    if matches!(sink.try_publish(event), PublishResult::Dropped | PublishResult::Closed)
                    {
                        worker_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
            .map_err(|e| CoreError::Internal {
                message: format!("falha ao iniciar thread de eventos: {e}"),
            })?;
        Ok(Self {
            tx: Some(tx),
            dropped,
            handle: Some(handle),
        })
    }

    /// Publica sem jamais bloquear o motor nem atrasar publicação de segmentos.
    fn try_emit(&self, event: CoreEvent) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        if tx.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    #[cfg(windows)]
    fn clone_sender(&self) -> Option<(SyncSender<CoreEvent>, Arc<AtomicU64>)> {
        self.tx
            .as_ref()
            .map(|tx| (tx.clone(), Arc::clone(&self.dropped)))
    }

    fn shutdown(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct SimulatedSessionState {
    session_id: Option<i64>,
    config_hash: Option<[u8; 32]>,
    exe_key: String,
    display_name: String,
    paused: bool,
    video_source: Option<Box<dyn VideoFrameSource>>,
    audio_source: Option<Box<dyn AudioFeedSource>>,
    video_assembler: VideoFragmentAssembler,
    audio_segmenter: AudioFragmentSegmenter,
    pending_thumbnails: Vec<ThumbnailPayload>,
    last_source_mask: u8,
}

struct EngineRuntimeState {
    clock: Arc<dyn Clock>,
    volume_provider: Arc<dyn VolumeSpaceProvider>,
    retention: RetentionEngine,
    config: AppConfig,
    config_path: Option<PathBuf>,
    home_dir: Option<PathBuf>,
    fixed_db_path: Option<PathBuf>,
    db_path: Option<PathBuf>,
    managed_root: Option<ManagedBufferRoot>,
    index: Option<StoreIndex>,
    shortcuts: Vec<ShortcutBinding>,
    recording_active: bool,
    storage_generation: u64,
    buffer_swap_in_progress: bool,
    running_export_id: Option<i64>,
    last_save_last_seconds: Option<u32>,
    capture_diagnostic: Option<String>,
    free_volume_bytes: u64,
    pending_suggested_game: Option<SuggestedGameInfo>,
    simulated: Option<SimulatedSessionState>,
    events: EventDispatcher,
    snapshot_cache: Arc<RwLock<Snapshot>>,
    reader_binding: Arc<RwLock<MediaReaderBinding>>,
    #[cfg(windows)]
    native_shared: Option<Arc<NativeRuntimeShared>>,
}

#[cfg(windows)]
struct NativeControls {
    recording_active: bool,
    config: AppConfig,
    pending_saves: Vec<(u32, i64)>,
    pending_confirmations: Vec<(String, String)>,
}

#[cfg(windows)]
#[derive(Default)]
struct NativeFeedback {
    session_id: Option<i64>,
    discoveries: Vec<crate::detect::CatalogGameRule>,
    diagnostic: Option<String>,
    active_game_name: Option<String>,
    active_session_state: Option<String>,
    pending_suggested_game: Option<SuggestedGameInfo>,
    free_volume_bytes: Option<u64>,
}

#[cfg(windows)]
struct NativeRuntimeShared {
    shutdown_flag: Arc<AtomicBool>,
    reader_binding: Arc<RwLock<MediaReaderBinding>>,
    snapshot_cache: Arc<RwLock<Snapshot>>,
    active_mic_telemetry: Arc<ActiveMicTelemetry>,
    event_tx: Option<(SyncSender<CoreEvent>, Arc<AtomicU64>)>,
    controls: Mutex<NativeControls>,
    feedback: Mutex<NativeFeedback>,
}

#[cfg(windows)]
impl NativeRuntimeShared {
    fn try_emit(&self, event: CoreEvent) {
        if let Some((tx, dropped)) = self.event_tx.as_ref() {
            if tx.try_send(event).is_err() {
                dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(windows)]
struct NativeRuntimeBridge(Arc<NativeRuntimeShared>);

#[cfg(windows)]
impl crate::engine::runtime::RuntimeControlBridge for NativeRuntimeBridge {
    fn allow_exit_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0.shutdown_flag)
    }

    fn storage_binding(&self) -> Option<(u64, PathBuf, ManagedBufferRoot)> {
        let guard = self.0.reader_binding.read().ok()?;
        Some((
            guard.storage_generation,
            guard.db_path.clone()?,
            guard.managed_root.clone()?,
        ))
    }

    fn controls(&self, revision: u64) -> (bool, Option<AppConfig>, Vec<(u32, i64)>) {
        let Ok(mut guard) = self.0.controls.lock() else {
            return (false, None, Vec::new());
        };
        let cfg = (guard.config.revision != revision).then(|| guard.config.clone());
        let saves = std::mem::take(&mut guard.pending_saves);
        (guard.recording_active, cfg, saves)
    }

    fn take_pending_game_confirmations(&self) -> Vec<(String, String)> {
        self.0
            .controls
            .lock()
            .map(|mut g| std::mem::take(&mut g.pending_confirmations))
            .unwrap_or_default()
    }

    fn recording_event(&self, event: CoreEvent) {
        if let CoreEvent::SessionStateChanged { session_id, .. } = &event {
            if let Ok(mut fb) = self.0.feedback.lock() {
                fb.session_id = Some(*session_id);
            }
            if let Ok(mut snap) = self.0.snapshot_cache.write() {
                snap.active_session_id = Some(*session_id);
            }
        }
        self.0.try_emit(event);
    }
    fn remember_game(&self, identity: &crate::detect::GameIdentity) {
        if let Ok(mut fb) = self.0.feedback.lock() {
            fb.discoveries.push(crate::detect::CatalogGameRule::new(
                &identity.exe_key,
                identity.display_name.clone(),
            ));
        }
    }
    fn expire_idle_mic_test(&self) {}

    fn purge_expired_plans(&self) -> Result<usize, Box<dyn std::error::Error>> {
        Ok(0)
    }

    fn set_capture_diagnostic(&self, diagnostic: Option<String>) {
        if let Ok(mut fb) = self.0.feedback.lock() {
            fb.diagnostic = diagnostic.clone();
        }
        if let Ok(mut snap) = self.0.snapshot_cache.write() {
            snap.capture_diagnostic = diagnostic.clone();
        }
        if let Some(message) = diagnostic {
            self.0.try_emit(CoreEvent::Diagnostic { message });
        }
    }

    fn capture_diagnostic(&self) -> Option<String> {
        self.0
            .feedback
            .lock()
            .ok()
            .and_then(|fb| fb.diagnostic.clone())
    }

    fn set_active_session_info(&self, game_name: Option<String>, state: Option<String>) {
        if let Ok(mut fb) = self.0.feedback.lock() {
            if game_name.is_none() {
                fb.session_id = None;
            }
            fb.active_game_name = game_name.clone();
            fb.active_session_state = state.clone();
        }
        let (recording_active, storage_generation) =
            if let Ok(mut snap) = self.0.snapshot_cache.write() {
                if game_name.is_none() {
                    snap.active_session_id = None;
                }
                snap.active_game_name = game_name.clone();
                snap.active_session_state = state.clone();
                (snap.recording_active, snap.storage_generation)
            } else {
                (false, 0)
            };
        self.0.try_emit(CoreEvent::StatusChanged {
            recording_active,
            session_state: state,
            active_game_name: game_name,
            storage_generation,
        });
    }

    fn set_detection_feedback(
        &self,
        _foreground_exe: Option<String>,
        _detection_status: Option<String>,
    ) {
    }

    fn set_pending_suggested_game(&self, suggestion: Option<SuggestedGameInfo>) {
        if let Ok(mut fb) = self.0.feedback.lock() {
            fb.pending_suggested_game = suggestion.clone();
        }
        let (recording_active, session_state, active_game_name, storage_generation) =
            if let Ok(mut snap) = self.0.snapshot_cache.write() {
                snap.pending_suggested_game = suggestion;
                (
                    snap.recording_active,
                    snap.active_session_state.clone(),
                    snap.active_game_name.clone(),
                    snap.storage_generation,
                )
            } else {
                (false, None, None, 0)
            };
        self.0.try_emit(CoreEvent::StatusChanged {
            recording_active,
            session_state,
            active_game_name,
            storage_generation,
        });
    }

    fn set_free_volume_bytes(&self, bytes: u64) {
        if let Ok(mut fb) = self.0.feedback.lock() {
            fb.free_volume_bytes = Some(bytes);
        }
        if let Ok(mut snap) = self.0.snapshot_cache.write() {
            snap.free_volume_bytes = bytes;
        }
    }

    fn active_mic_telemetry(&self) -> Arc<ActiveMicTelemetry> {
        Arc::clone(&self.0.active_mic_telemetry)
    }

    fn claim_export(&self) -> Result<Option<(i64, Arc<AtomicBool>)>, StoreError> {
        Ok(None)
    }

    fn finish_export(&self) {}
}

impl EngineRuntimeState {
    fn build_snapshot(&self) -> Snapshot {
        let managed_bytes = self
            .index
            .as_ref()
            .and_then(|i| i.total_managed_bytes().ok())
            .unwrap_or(0);
        let (ready_segments_count, latest_segment_id, _) = self
            .index
            .as_ref()
            .and_then(|i| i.ready_segments_summary().ok())
            .unwrap_or((0, 0, None));
        let active_export_ids = self
            .index
            .as_ref()
            .and_then(|i| i.list_active_export_ids().ok())
            .unwrap_or_default();
        let (active_session_id, active_game_name, active_session_state) =
            if let Some(sim) = self.simulated.as_ref() {
                (
                    sim.session_id,
                    Some(sim.display_name.clone()),
                    Some(if sim.paused {
                        "paused".to_string()
                    } else {
                        "recording".to_string()
                    }),
                )
            } else {
                (
                    None,
                    None,
                    Some(if self.recording_active {
                        "armed".to_string()
                    } else {
                        "disarmed".to_string()
                    }),
                )
            };

        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut snapshot = Snapshot {
            protocol_version: PROTOCOL_VERSION,
            config_revision: self.config.revision,
            recording_active: self.recording_active,
            active_plan_count: self.retention.plans().active_plan_count(),
            active_export_ids,
            discord_rpc_compiled: DISCORD_RPC_COMPILED,
            drive_compiled: DRIVE_COMPILED,
            last_save_last_seconds: self.last_save_last_seconds,
            capture_diagnostic: self.capture_diagnostic.clone(),
            managed_bytes,
            free_volume_bytes: self.free_volume_bytes,
            active_session_id,
            active_game_name,
            active_session_state,
            pending_suggested_game: self.pending_suggested_game.clone(),
            ready_segments_count,
            latest_segment_id,
            storage_generation: self.storage_generation,
            buffer_root: self.config.buffer_root.clone(),
            export_root: self.config.export_root.clone(),
        };

        #[cfg(windows)]
        if let Some(shared) = self.native_shared.as_ref() {
            if let Ok(fb) = shared.feedback.lock() {
                if fb.diagnostic.is_some() {
                    snapshot.capture_diagnostic = fb.diagnostic.clone();
                }
                snapshot.active_session_id = fb.session_id;
                if fb.active_game_name.is_some() {
                    snapshot.active_game_name = fb.active_game_name.clone();
                }
                if fb.active_session_state.is_some() {
                    snapshot.active_session_state = fb.active_session_state.clone();
                }
                if fb.pending_suggested_game.is_some() {
                    snapshot.pending_suggested_game = fb.pending_suggested_game.clone();
                }
                if let Some(free) = fb.free_volume_bytes {
                    snapshot.free_volume_bytes = free;
                }
            }
        }

        snapshot
    }

    fn sync_snapshot(&self) {
        #[cfg(windows)]
        if let Some(shared) = self.native_shared.as_ref() {
            if let Ok(mut ctrl) = shared.controls.lock() {
                ctrl.recording_active = self.recording_active;
                if ctrl.config.revision != self.config.revision {
                    ctrl.config = self.config.clone();
                }
            }
        }
        let snap = self.build_snapshot();
        if let Ok(mut guard) = self.snapshot_cache.write() {
            *guard = snap;
        }
    }

    #[cfg(windows)]
    fn poll_native_queued_exports(&mut self) {
        let discoveries = self
            .native_shared
            .as_ref()
            .and_then(|s| {
                s.feedback
                    .lock()
                    .ok()
                    .map(|mut f| std::mem::take(&mut f.discoveries))
            })
            .unwrap_or_default();
        if !discoveries.is_empty() && !self.config.strict_mode {
            let mut catalog = self.config.known_catalog.clone();
            for rule in discoveries {
                if !catalog.iter().any(|r| r.exe_key == rule.exe_key)
                    && !self.config.blocklist.contains(&rule.exe_key)
                {
                    catalog.push(rule);
                }
            }
            if catalog.len() != self.config.known_catalog.len() {
                if let Err(err) = self.handle_set_config(
                    self.config.revision,
                    ConfigPatch {
                        known_catalog: Some(catalog),
                        ..Default::default()
                    },
                ) {
                    crate::logging::log(format!("Falha ao salvar jogo detectado: {err:?}"));
                }
            }
        }
        if self.native_shared.is_none() || self.running_export_id.is_some() {
            return;
        }
        let Some(root) = self.managed_root.clone() else {
            return;
        };
        let Some(idx) = self.index.as_mut() else {
            return;
        };
        let Ok(Some(export_id)) = idx.next_queued_export_id() else {
            return;
        };
        let split_explicit = idx
            .get_export(export_id)
            .ok()
            .flatten()
            .and_then(|e| e.plan_id)
            .is_some_and(|p| p.starts_with("split-"));
        let strategy = if split_explicit {
            MultiRunStrategy::SplitByRunNo
        } else {
            MultiRunStrategy::CompactWithElst
        };
        let now_utc = self.clock.now_utc_ms();
        self.running_export_id = Some(export_id);
        self.events.try_emit(CoreEvent::ExportUpdated {
            export_id,
            state: "remuxing".to_string(),
        });
        let res = execute_queued_export_job(idx, &root, export_id, strategy, None, now_utc);
        self.running_export_id = None;
        match res {
            Ok(_) => {
                self.events.try_emit(CoreEvent::ExportUpdated {
                    export_id,
                    state: "local_ready".to_string(),
                });
            }
            Err(err) => {
                let _ = idx.transition_export_state(
                    export_id,
                    crate::store::index::ExportDbState::Failed,
                    self.clock.now_utc_ms(),
                    Some("remux_failed"),
                );
                crate::logging::log(format!("Exportação em fila {export_id} falhou: {err}"));
                self.events.try_emit(CoreEvent::ExportUpdated {
                    export_id,
                    state: "failed".to_string(),
                });
            }
        }
    }

    fn sync_reader_binding(&self) {
        if let Ok(mut guard) = self.reader_binding.write() {
            guard.storage_generation = self.storage_generation;
            guard.db_path = self.db_path.clone();
            guard.managed_root = self.managed_root.clone();
        }
    }

    fn handle_command(&mut self, command: Command) -> Result<CommandReply, CoreError> {
        let result = match command {
            Command::GetSnapshot => Ok(CommandReply::Snapshot(self.build_snapshot())),
            Command::ToggleRecording => {
                self.recording_active = !self.recording_active;
                let snap = self.build_snapshot();
                self.events.try_emit(CoreEvent::StatusChanged {
                    recording_active: snap.recording_active,
                    session_state: snap.active_session_state.clone(),
                    active_game_name: snap.active_game_name.clone(),
                    storage_generation: snap.storage_generation,
                });
                Ok(CommandReply::RecordingToggled {
                    recording_active: self.recording_active,
                })
            }
            Command::SetRecordingActive { active } => {
                self.recording_active = active;
                let snap = self.build_snapshot();
                self.events.try_emit(CoreEvent::StatusChanged {
                    recording_active: snap.recording_active,
                    session_state: snap.active_session_state.clone(),
                    active_game_name: snap.active_game_name.clone(),
                    storage_generation: snap.storage_generation,
                });
                Ok(CommandReply::RecordingToggled {
                    recording_active: self.recording_active,
                })
            }
            Command::GetConfig => {
                let managed_bytes = self
                    .index
                    .as_ref()
                    .and_then(|i| i.total_managed_bytes().ok())
                    .unwrap_or(0);
                let games = self
                    .index
                    .as_ref()
                    .and_then(|i| i.list_games().ok())
                    .unwrap_or_default();
                Ok(CommandReply::Config {
                    config: self.config.clone(),
                    shortcuts: self.shortcuts.clone(),
                    games,
                    managed_bytes,
                    free_volume_bytes: self.free_volume_bytes,
                })
            }
            Command::SetConfig {
                expected_revision,
                patch,
            } => self.handle_set_config(expected_revision, patch),
            Command::UpdateShortcuts { bindings } => {
                if let Err(conflict) = validate_shortcut_bindings(&bindings) {
                    return Err(CoreError::ShortcutConflict {
                        label: conflict.label,
                        reason: conflict.reason,
                    });
                }
                self.shortcuts = bindings.clone();
                Ok(CommandReply::ShortcutsUpdated { bindings })
            }
            Command::ResolveSuggestedGame {
                exe_key,
                display_name,
                action,
            } => {
                let (next, _) =
                    apply_suggested_game_action(&self.config, &exe_key, &display_name, action)
                        .map_err(|message| CoreError::InvalidRequest { message })?;
                if action != SuggestedGameAction::Ignore {
                    if let Some(path) = self.config_path.as_ref() {
                        next.save_atomic(path)?;
                    }
                    self.config = next.clone();
                }
                self.pending_suggested_game = None;
                #[cfg(windows)]
                if let Some(shared) = self.native_shared.as_ref() {
                    if let Ok(mut fb) = shared.feedback.lock() {
                        fb.pending_suggested_game = None;
                    }
                    if action == SuggestedGameAction::AllowAndRecord {
                        if let Ok(mut ctrl) = shared.controls.lock() {
                            ctrl.pending_confirmations
                                .push((exe_key.clone(), display_name.clone()));
                        }
                    }
                }
                self.events.try_emit(CoreEvent::ConfigUpdated {
                    revision: self.config.revision,
                    storage_generation: self.storage_generation,
                });
                Ok(CommandReply::ConfigUpdated {
                    config: self.config.clone(),
                    storage_generation: self.storage_generation,
                })
            }
            Command::QueryTimeline {
                from_utc_ms,
                to_utc_ms,
                cursor,
                limit,
            } => {
                if to_utc_ms <= from_utc_ms {
                    return Err(CoreError::InvalidRequest {
                        message: "janela UTC inválida (to_utc_ms <= from_utc_ms)".to_string(),
                    });
                }
                let eff_limit = if limit == 0 { 200 } else { limit };
                let page = match self.index.as_ref() {
                    Some(idx) => {
                        idx.query_timeline_page(from_utc_ms, to_utc_ms, cursor, eff_limit)?
                    }
                    None => TimelinePage {
                        items: Vec::new(),
                        next_cursor: None,
                        has_more: false,
                    },
                };
                Ok(CommandReply::TimelinePage(page))
            }
            Command::ListThumbnails {
                session_id,
                from_ms,
                to_ms,
                cursor,
                limit,
            } => {
                if to_ms <= from_ms {
                    return Err(CoreError::InvalidRequest {
                        message: "intervalo inválido (to_ms <= from_ms)".to_string(),
                    });
                }
                let eff_limit = if limit == 0 { 128 } else { limit };
                let Some(idx) = self.index.as_ref() else {
                    return Ok(CommandReply::ThumbnailsPage {
                        items: Vec::new(),
                        next_cursor: None,
                        has_more: false,
                    });
                };
                let (rows, next_cursor, has_more) =
                    idx.list_thumbnails_in_range(session_id, from_ms, to_ms, cursor, eff_limit)?;
                let items = rows
                    .into_iter()
                    .map(|t| ThumbnailDescriptor {
                        thumbnail_id: t.thumbnail_id,
                        segment_id: t.segment_id,
                        session_id: t.session_id,
                        timestamp_ms: t.timestamp_ms,
                        width: t.width,
                        height: t.height,
                        size_bytes: t.size_bytes,
                    })
                    .collect();
                Ok(CommandReply::ThumbnailsPage {
                    items,
                    next_cursor,
                    has_more,
                })
            }
            Command::GetSessionMediaLayout { session_id } => {
                let root = self
                    .managed_root
                    .as_ref()
                    .ok_or_else(|| CoreError::InvalidState {
                        message: "ManagedBufferRoot indisponível".to_string(),
                    })?;
                let idx = self.index.as_ref().ok_or_else(|| CoreError::InvalidState {
                    message: "StoreIndex indisponível".to_string(),
                })?;
                let session = idx
                    .get_session(session_id)?
                    .ok_or_else(|| CoreError::NotFound {
                        message: format!("sessão {session_id} não encontrada"),
                    })?;
                let mut ready_segments = idx.list_ready_segments_for_session(session_id)?;
                ready_segments.sort_by_key(|s| (s.run_no, s.seq, s.start_ms));
                let init_abs_path = root
                    .resolve_safe_rel_path(&session.init_path)?
                    .to_string_lossy()
                    .into_owned();
                let mut segments = Vec::with_capacity(ready_segments.len());
                for seg in ready_segments {
                    if let Ok(abs) = root.resolve_safe_rel_path(&seg.rel_path) {
                        segments.push(SessionSegmentMedia {
                            segment_id: seg.segment_id,
                            seq: seg.seq,
                            run_no: seg.run_no,
                            start_ms: seg.start_ms,
                            end_ms: seg.end_ms,
                            abs_path: abs.to_string_lossy().into_owned(),
                        });
                    }
                }
                Ok(CommandReply::SessionMediaLayout(SessionMediaLayoutInfo {
                    session_id,
                    init_abs_path,
                    width: session.width,
                    height: session.height,
                    segments,
                }))
            }
            Command::ListExports { limit } => {
                let eff_limit = if limit == 0 { 50 } else { limit };
                let items = match self.index.as_ref() {
                    Some(idx) => idx.list_recent_exports(eff_limit)?,
                    None => Vec::new(),
                };
                Ok(CommandReply::ExportsList { items })
            }
            Command::CreateExportPlan {
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                segment_ids,
                ttl_ms,
            } => {
                self.ensure_not_swapping_buffer()?;
                let plan_id = generate_uuid_v4().map_err(|e| CoreError::Internal {
                    message: e.to_string(),
                })?;
                let request_key = generate_request_key_hex().map_err(|e| CoreError::Internal {
                    message: e.to_string(),
                })?;
                let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
                    message: "StoreIndex indisponível".to_string(),
                })?;
                let params = CreateExportPlanParams {
                    plan_id: plan_id.clone(),
                    request_key: request_key.clone(),
                    session_id,
                    game_name,
                    in_ms,
                    out_ms,
                    actual_in_ms: None,
                    actual_out_ms: None,
                    mode,
                    local_path,
                    segment_ids,
                    created_utc_ms: 0,
                    expires_utc_ms: 0,
                };
                let ExportRecord { export_id, .. } =
                    self.retention
                        .plans_mut()
                        .create_plan(idx, params, ttl_ms.unwrap_or(DEFAULT_PLAN_TTL_MS))?;
                Ok(CommandReply::ExportPlanCreated {
                    export_id,
                    plan_id,
                    request_key,
                })
            }
            Command::PlanExport {
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                strategy,
                request_key,
                ttl_ms,
            } => self.handle_plan_export(
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                strategy,
                request_key,
                ttl_ms.unwrap_or(DEFAULT_PLAN_TTL_MS),
            ),
            Command::ConfirmExportPlan {
                plan_id,
                request_key,
                upload,
            } => {
                self.ensure_not_swapping_buffer()?;
                if upload {
                    return Err(CoreError::unsupported(
                        "drive",
                        "upload em ConfirmExportPlan indisponível sem a feature `drive`",
                    ));
                }
                let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
                    message: "StoreIndex indisponível".to_string(),
                })?;
                let export_id = self
                    .retention
                    .plans_mut()
                    .confirm_plan(idx, &plan_id, &request_key)?;
                self.events.try_emit(CoreEvent::ExportUpdated {
                    export_id,
                    state: "queued".to_string(),
                });
                Ok(CommandReply::ExportPlanConfirmed { export_id, upload })
            }
            Command::CancelExport { export_id } => {
                let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
                    message: "StoreIndex indisponível".to_string(),
                })?;
                let now_utc = self.clock.now_utc_ms();
                let (deleted_planning_row, tail_snapshot_removed) = cancel_export_job(
                    idx,
                    self.retention.plans_mut(),
                    self.managed_root.as_ref(),
                    export_id,
                    now_utc,
                )?;
                self.events.try_emit(CoreEvent::ExportUpdated {
                    export_id,
                    state: "cancelled".to_string(),
                });
                Ok(CommandReply::ExportCancelled {
                    export_id,
                    deleted_planning_row,
                    tail_snapshot_removed,
                })
            }
            Command::StartSaveLast {
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                request_key,
                upload,
            } => {
                self.ensure_not_swapping_buffer()?;
                if upload {
                    return Err(CoreError::unsupported(
                        "drive",
                        "upload em StartSaveLast indisponível sem a feature `drive`",
                    ));
                }
                if out_ms <= in_ms {
                    return Err(CoreError::InvalidRequest {
                        message: "intervalo de StartSaveLast inválido (out_ms <= in_ms)"
                            .to_string(),
                    });
                }
                let req_key = match request_key {
                    Some(k) if !k.trim().is_empty() => k,
                    _ => generate_request_key_hex().map_err(|e| CoreError::Internal {
                        message: e.to_string(),
                    })?,
                };
                let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
                    message: "StoreIndex indisponível".to_string(),
                })?;
                let _ = self.retention.plans_mut().purge_expired_plans(idx);
                let ready = idx.list_ready_segments_for_session(session_id)?;
                let ready_segment_ids =
                    select_ready_segment_ids_for_save_last(&ready, in_ms, out_ms);
                let rec = idx.create_save_last_export(&CreateSaveLastParams {
                    request_key: req_key,
                    session_id,
                    game_name,
                    in_ms,
                    out_ms,
                    mode,
                    local_path,
                    created_utc_ms: self.clock.now_utc_ms(),
                    ready_segment_ids,
                    tail_snapshot_path: None,
                })?;
                let pinned = idx.get_export_pinned_segment_ids(rec.export_id)?;
                self.last_save_last_seconds =
                    Some(((out_ms.saturating_sub(in_ms)).div_ceil(1_000)).max(1) as u32);
                self.events.try_emit(CoreEvent::ExportUpdated {
                    export_id: rec.export_id,
                    state: "awaiting_tail".to_string(),
                });
                Ok(CommandReply::SaveLastJobCreated {
                    export_id: rec.export_id,
                    request_key: rec.request_key,
                    pinned_segment_ids: pinned,
                    tail_snapshot_path: None,
                })
            }
            Command::SaveLast { seconds, upload } => {
                if upload {
                    return Err(CoreError::unsupported(
                        "drive",
                        "upload em SaveLast indisponível sem a feature `drive`",
                    ));
                }
                if seconds == 0 {
                    return Err(CoreError::InvalidRequest {
                        message: "duração de SaveLast deve ser > 0 segundos".to_string(),
                    });
                }
                self.ensure_not_swapping_buffer()?;
                let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
                    message: "Índice indisponível".into(),
                })?;
                #[cfg(windows)]
                if let Some(shared) = &self.native_shared {
                    let active = shared.feedback.lock().ok().and_then(|fb| {
                        fb.session_id.filter(|_| fb.active_session_state.as_deref() == Some("recording"))
                    });
                    // Um primeiro IDR pode estar sendo selado. Se houver histórico e
                    // a nova sessão ainda estiver vazia, salve o histórico já disponível.
                    if let Some(id) = active {
                        if idx.save_last_target()?.is_none_or(|t| t.0 == id) {
                            let mut ctrl = shared.controls.lock().map_err(|_| CoreError::Internal {
                                message: "Controle de captura indisponível".into(),
                            })?;
                            ctrl.pending_saves.push((seconds, self.clock.now_qpc()));
                            self.last_save_last_seconds = Some(seconds);
                            return Ok(CommandReply::SaveLastAccepted { seconds, upload });
                        }
                    }
                }
                let export_id = super::export_ops::save_sealed_history(
                    idx, &self.config, seconds, self.clock.now_utc_ms(),
                )?;
                self.events.try_emit(CoreEvent::ExportUpdated { export_id, state: "queued".into() });
                self.last_save_last_seconds = Some(seconds);
                Ok(CommandReply::SaveLastAccepted { seconds, upload })
            }
            Command::ExecuteExport {
                export_id,
                strategy,
            } => {
                self.ensure_not_swapping_buffer()?;
                let root = self
                    .managed_root
                    .clone()
                    .ok_or_else(|| CoreError::InvalidState {
                        message: "ManagedBufferRoot indisponível".to_string(),
                    })?;
                let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
                    message: "StoreIndex indisponível".to_string(),
                })?;
                let now_utc = self.clock.now_utc_ms();
                self.running_export_id = Some(export_id);
                let res = execute_queued_export_job(idx, &root, export_id, strategy, None, now_utc);
                self.running_export_id = None;
                let report = res?;
                let total_output_bytes: u64 = report.files.iter().map(|a| a.size_bytes).sum();
                self.events.try_emit(CoreEvent::ExportUpdated {
                    export_id,
                    state: "local_ready".to_string(),
                });
                Ok(CommandReply::ExportCompleted {
                    export_id,
                    output_paths: report
                        .files
                        .iter()
                        .map(|a| a.path.to_string_lossy().to_string())
                        .collect(),
                    actual_in_ms: report.actual_in_ms,
                    actual_out_ms: report.actual_out_ms,
                    total_output_bytes,
                    encoder_calls: u64::from(report.encoder_calls),
                })
            }
            Command::ReleasePlan { export_id } => {
                let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
                    message: "StoreIndex indisponível".to_string(),
                })?;
                let deleted = self.retention.plans_mut().cancel_plan(idx, export_id)?;
                Ok(CommandReply::PlanReleased { export_id, deleted })
            }
            Command::ReleaseAllUnconfirmedPlans => {
                let deleted_count = if let Some(idx) = self.index.as_mut() {
                    self.retention.plans_mut().on_ui_disconnected(idx)?
                } else {
                    0
                };
                Ok(CommandReply::AllUnconfirmedPlansReleased { deleted_count })
            }
            Command::RunRetentionMaintenance {
                pending_write_bytes,
            } => {
                let root = self
                    .managed_root
                    .clone()
                    .ok_or_else(|| CoreError::InvalidState {
                        message: "ManagedBufferRoot indisponível".to_string(),
                    })?;
                let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
                    message: "StoreIndex indisponível".to_string(),
                })?;
                let report = self.retention.run_maintenance(
                    idx,
                    &self.config,
                    &root,
                    pending_write_bytes,
                )?;
                if let Some(free) = report.free_bytes_observed {
                    self.free_volume_bytes = free;
                }
                Ok(CommandReply::RetentionMaintenance(report))
            }
            Command::QueryAutostart { current_exe } => {
                let status = query_autostart_status(current_exe.as_deref())?;
                Ok(CommandReply::Autostart(status))
            }
            Command::SetAutostart {
                enabled,
                current_exe,
            } => {
                let status = set_autostart_enabled(enabled, current_exe.as_deref())?;
                Ok(CommandReply::Autostart(status))
            }
            Command::Voice { .. } => Err(CoreError::unsupported(
                "discord-rpc",
                "controle de voz indisponível sem a feature `discord-rpc`",
            )),
            Command::ConnectService { service } | Command::DisconnectService { service } => {
                Err(CoreError::unsupported(
                    service.feature_name(),
                    format!(
                        "serviço opcional `{}` indisponível neste perfil de compilação",
                        service.feature_name()
                    ),
                ))
            }
            Command::RetryUpload { .. } => Err(CoreError::unsupported(
                "drive",
                "retry de upload indisponível sem a feature `drive`",
            )),
            Command::StartSimulatedSession {
                exe_key,
                display_name,
                width,
                height,
                fps,
                video,
                audio,
            } => self.handle_start_simulated_session(
                exe_key,
                display_name,
                width,
                height,
                fps,
                video,
                audio,
            ),
            Command::PollSimulatedCapture => {
                let published_segment_ids = self.poll_simulated_capture()?;
                Ok(CommandReply::SimulatedCapturePolled {
                    published_segment_ids,
                })
            }
            Command::PauseSimulatedSession { reason } => {
                self.handle_pause_simulated_session(reason)
            }
            Command::ResumeSimulatedSession {
                break_reason,
                video,
                audio,
            } => self.handle_resume_simulated_session(break_reason, video, audio),
            Command::StopSimulatedSession => self.handle_stop_simulated_session(),
            Command::TriggerSimulatedSaveLast {
                duration_ms,
                request_key,
                local_path,
                mode,
                max_video_pts_90k,
            } => self.handle_simulated_save_last(
                duration_ms,
                request_key,
                local_path,
                mode,
                max_video_pts_90k,
            ),
        };
        self.sync_snapshot();
        result
    }

    fn ensure_not_swapping_buffer(&self) -> Result<(), CoreError> {
        if self.buffer_swap_in_progress {
            Err(CoreError::BufferSwapInProgress)
        } else {
            Ok(())
        }
    }

    fn handle_set_config(
        &mut self,
        expected_revision: u64,
        patch: ConfigPatch,
    ) -> Result<CommandReply, CoreError> {
        let mut next = self.config.clone();
        next.apply_patch(expected_revision, patch)?;

        let renamed = next
            .known_catalog
            .iter()
            .filter(|game| !self.config.known_catalog.contains(game))
            .cloned()
            .collect::<Vec<_>>();
        let buffer_root_changed = next.buffer_root != self.config.buffer_root;
        if buffer_root_changed {
            self.buffer_swap_in_progress = true;
            let swap_res = self.perform_hot_buffer_root_swap(&next);
            self.buffer_swap_in_progress = false;
            swap_res?;
        } else {
            if let Some(config_path) = self.config_path.as_ref() {
                if let Err(err) = std::fs::create_dir_all(&next.export_root) {
                    return Err(CoreError::InvalidRequest {
                        message: format!(
                            "não foi possível preparar export_root ({}): {err}",
                            next.export_root.display()
                        ),
                    });
                }
                next.save_atomic(config_path)?;
            }
            self.config = next.clone();
        }

        if let Some(index) = self.index.as_ref() {
            for game in renamed {
                if let Err(err) = index.rename_catalog_game(&game.exe_key, &game.display_name) {
                    crate::logging::log(format!("Falha ao atualizar nome no histórico: {err}"));
                }
            }
        }
        self.events.try_emit(CoreEvent::ConfigUpdated {
            revision: self.config.revision,
            storage_generation: self.storage_generation,
        });
        Ok(CommandReply::ConfigUpdated {
            config: self.config.clone(),
            storage_generation: self.storage_generation,
        })
    }

    /// Troca a quente de `buffer_root` (Spec §2.3):
    /// 1. Rejeita imediatamente com `BufferSwapConflict { active_export_ids }` se existir qualquer
    ///    plano ou job em `planning`, `awaiting_tail`, `queued` ou `remuxing`.
    /// 2. Fecha captura ativa, inicializa o novo `ManagedBufferRoot` e abre o novo `StoreIndex`.
    /// 3. Persiste `config.json` atomicamente (preservando campos desconhecidos/aninhados).
    /// 4. Faz checkpoint e fecha o índice antigo, incrementa `storage_generation`, atualiza o
    ///    `MediaReader` e só então emite `CoreEvent::StorageChanged`.
    fn perform_hot_buffer_root_swap(&mut self, next: &AppConfig) -> Result<(), CoreError> {
        if let Some(idx) = self.index.as_mut() {
            let blockers = check_buffer_root_swap_blockers(
                idx,
                self.retention.plans_mut(),
                self.running_export_id,
            )?;
            if !blockers.is_empty() {
                return Err(CoreError::BufferSwapConflict {
                    active_export_ids: blockers,
                    message: "troca de buffer_root recusada: existem planos ou exportações ativos"
                        .to_string(),
                });
            }
        } else if let Some(running_id) = self.running_export_id {
            return Err(CoreError::BufferSwapConflict {
                active_export_ids: vec![running_id],
                message: "troca de buffer_root recusada: exportação em execução".to_string(),
            });
        }

        // Fecha sessão simulada ativa antes de desconectar o volume antigo.
        if self.simulated.is_some() {
            let _ = self.handle_stop_simulated_session();
        }

        std::fs::create_dir_all(&next.export_root).map_err(|e| CoreError::InvalidRequest {
            message: format!(
                "não foi possível preparar export_root ({}): {e}",
                next.export_root.display()
            ),
        })?;
        std::fs::create_dir_all(&next.buffer_root).map_err(|e| CoreError::InvalidRequest {
            message: format!(
                "não foi possível criar/acessar buffer_root ({}): {e}",
                next.buffer_root.display()
            ),
        })?;

        let new_root = ManagedBufferRoot::configured(&next.buffer_root, self.home_dir.as_deref())?;
        let new_db_path = self
            .fixed_db_path
            .clone()
            .unwrap_or_else(|| new_root.dir().join("index.sqlite"));
        let new_store = StoreIndex::open(&new_db_path)?;
        if self.fixed_db_path.is_none() {
            crate::store::recover_store(&new_db_path, &new_root,
                &crate::store::RecoveryOptions::for_boot(self.clock.now_utc_ms())
                    .with_export_root(next.export_root.clone()))?;
        }
        let new_free = self
            .volume_provider
            .query_free_bytes(new_root.dir())
            .unwrap_or(self.free_volume_bytes);

        if let Some(config_path) = self.config_path.as_ref() {
            next.save_atomic(config_path)?;
        }

        // Drena e fecha o índice antigo somente depois que o novo está pronto e validado.
        if let Some(old_store) = self.index.as_mut() {
            let _ = self.retention.plans_mut().on_ui_disconnected(old_store);
            let _ = old_store.checkpoint_passive();
        }
        self.index = Some(new_store);
        self.managed_root = Some(new_root);
        self.db_path = Some(new_db_path);
        self.free_volume_bytes = new_free;
        self.storage_generation = self.storage_generation.saturating_add(1);
        self.capture_diagnostic = None;
        self.config = next.clone();

        self.sync_reader_binding();
        self.sync_snapshot();

        self.events.try_emit(CoreEvent::StorageChanged {
            storage_generation: self.storage_generation,
            buffer_root: self.config.buffer_root.clone(),
            free_volume_bytes: self.free_volume_bytes,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_plan_export(
        &mut self,
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        strategy: MultiRunStrategy,
        explicit_request_key: Option<String>,
        ttl_ms: u64,
    ) -> Result<CommandReply, CoreError> {
        self.ensure_not_swapping_buffer()?;
        let plan_id = generate_uuid_v4().map_err(|e| CoreError::Internal {
            message: e.to_string(),
        })?;
        let request_key = match explicit_request_key {
            Some(k) if !k.trim().is_empty() => k,
            _ => generate_request_key_hex().map_err(|e| CoreError::Internal {
                message: e.to_string(),
            })?,
        };
        let root = self
            .managed_root
            .clone()
            .ok_or_else(|| CoreError::InvalidState {
                message: "ManagedBufferRoot indisponível".to_string(),
            })?;
        let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
            message: "StoreIndex indisponível".to_string(),
        })?;
        let _ = self.retention.plans_mut().purge_expired_plans(idx);

        let session = idx
            .get_session(session_id)?
            .ok_or_else(|| CoreError::NotFound {
                message: format!("sessão {session_id} não encontrada"),
            })?;
        let ready_segments = idx.list_ready_segments_for_session(session_id)?;
        let init_abs = root.resolve_safe_rel_path(&session.init_path)?;
        let candidates = filter_candidate_segments_for_plan(&ready_segments, in_ms, out_ms);
        let sources = segments_to_remux_sources(&root, &candidates)?;
        let prepared = plan_remux_selection(&init_abs, &sources, in_ms, out_ms, mode, strategy)?;

        if let Ok(Some(existing)) = idx.find_export_by_request_key(&request_key) {
            let pinned = idx
                .get_export_pinned_segment_ids(existing.export_id)
                .unwrap_or_default();
            return Ok(CommandReply::ExportPlanned(PlannedExportSummary {
                export_id: existing.export_id,
                plan_id: existing.plan_id.unwrap_or(plan_id),
                request_key: existing.request_key,
                requested_in_ms: in_ms,
                requested_out_ms: out_ms,
                actual_in_ms: prepared.summary.actual_in_ms,
                actual_out_ms: prepared.summary.actual_out_ms,
                compacted_pause_ms: prepared.summary.compacted_pause_ms,
                run_count: prepared.summary.runs.len(),
                pinned_segment_ids: pinned,
                estimated_output_bytes: prepared.summary.estimated_output_bytes,
                requires_multi_run_confirmation: prepared.summary.runs.len() > 1,
            }));
        }

        let plan_id = if strategy == MultiRunStrategy::SplitByRunNo {
            format!("split-{plan_id}")
        } else {
            plan_id
        };
        let pinned_ids = prepared.summary.pinned_segment_ids.clone();
        let params = CreateExportPlanParams {
            plan_id: plan_id.clone(),
            request_key: request_key.clone(),
            session_id,
            game_name,
            in_ms,
            out_ms,
            actual_in_ms: Some(prepared.summary.actual_in_ms),
            actual_out_ms: Some(prepared.summary.actual_out_ms),
            mode,
            local_path,
            segment_ids: pinned_ids.clone(),
            created_utc_ms: 0,
            expires_utc_ms: 0,
        };
        let ExportRecord { export_id, .. } =
            self.retention.plans_mut().create_plan(idx, params, ttl_ms)?;
        Ok(CommandReply::ExportPlanned(PlannedExportSummary {
            export_id,
            plan_id,
            request_key,
            requested_in_ms: prepared.summary.requested_in_ms,
            requested_out_ms: prepared.summary.requested_out_ms,
            actual_in_ms: prepared.summary.actual_in_ms,
            actual_out_ms: prepared.summary.actual_out_ms,
            compacted_pause_ms: prepared.summary.compacted_pause_ms,
            run_count: prepared.summary.runs.len(),
            pinned_segment_ids: pinned_ids,
            estimated_output_bytes: prepared.summary.estimated_output_bytes,
            requires_multi_run_confirmation: prepared.summary.runs.len() > 1,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_start_simulated_session(
        &mut self,
        exe_key: String,
        display_name: String,
        width: u32,
        height: u32,
        fps: u32,
        video: Box<dyn VideoFrameSource>,
        audio: Box<dyn AudioFeedSource>,
    ) -> Result<CommandReply, CoreError> {
        if self.simulated.is_some() {
            let _ = self.handle_stop_simulated_session();
        }
        let mut vcfg = VideoAssemblerConfig::new(width, height, fps);
        let asc = audio.audio_specific_config();
        if !asc.is_empty() {
            vcfg.aac_audio_specific_config = asc;
        }
        vcfg.aac_bitrate_bps = self.config.aac_bitrate_bps as u32;
        let source_mask = audio.source_mask();

        self.simulated = Some(SimulatedSessionState {
            session_id: None,
            config_hash: None,
            exe_key,
            display_name,
            paused: false,
            video_source: Some(video),
            audio_source: Some(audio),
            video_assembler: VideoFragmentAssembler::new(vcfg),
            audio_segmenter: AudioFragmentSegmenter::new(),
            pending_thumbnails: Vec::new(),
            last_source_mask: source_mask,
        });
        self.recording_active = true;
        let _ = self.poll_simulated_capture()?;
        let session_id = self
            .simulated
            .as_ref()
            .and_then(|s| s.session_id)
            .unwrap_or(0);
        let run_no = self
            .simulated
            .as_ref()
            .map(|s| s.video_assembler.current_run_no())
            .unwrap_or(1);
        if session_id > 0 {
            self.events.try_emit(CoreEvent::SessionStateChanged {
                session_id,
                state: "recording".to_string(),
                run_no,
            });
        }
        Ok(CommandReply::SimulatedSessionStarted { session_id, run_no })
    }

    fn poll_simulated_capture(&mut self) -> Result<Vec<i64>, CoreError> {
        let Some(sim) = self.simulated.as_mut() else {
            return Ok(Vec::new());
        };
        if sim.paused {
            return Ok(Vec::new());
        }

        let audio_events = sim
            .audio_source
            .as_mut()
            .map(|a| a.poll_events())
            .unwrap_or_default();
        for ev in audio_events {
            match ev {
                AudioFeedEvent::EncodedBatch {
                    tracks,
                    source_mask,
                } => {
                    sim.last_source_mask = source_mask;
                    sim.audio_segmenter
                        .push_encoded_batch(tracks)
                        .map_err(|e| CoreError::Internal {
                            message: e.to_string(),
                        })?;
                }
                AudioFeedEvent::Error(msg) => {
                    self.capture_diagnostic = Some(msg.clone());
                    self.events.try_emit(CoreEvent::Diagnostic { message: msg });
                }
                AudioFeedEvent::ProcessAudio { .. } | AudioFeedEvent::MicrophoneAudio(_) => {}
            }
        }

        let video_events = sim
            .video_source
            .as_mut()
            .map(|v| v.poll_events())
            .unwrap_or_default();
        let mut sealed_segments = Vec::new();
        for ev in video_events {
            match ev {
                VideoSourceEvent::EncodedPacket {
                    pts_90k,
                    utc_ms,
                    annex_b,
                    ..
                } => {
                    if let Some(sealed) = sim
                        .video_assembler
                        .push_annex_b_packet(&annex_b, pts_90k, utc_ms)
                        .map_err(|e| CoreError::Remux {
                            message: e.to_string(),
                        })?
                    {
                        sealed_segments.push(sealed);
                    }
                }
                VideoSourceEvent::ThumbnailReady(payload) => {
                    sim.pending_thumbnails.push(payload);
                }
                VideoSourceEvent::WindowClosed => {
                    self.capture_diagnostic = Some("janela fechada".to_string());
                }
                VideoSourceEvent::WindowUnavailable { diagnostic } => {
                    self.capture_diagnostic = Some(diagnostic.clone());
                    self.events.try_emit(CoreEvent::Diagnostic {
                        message: diagnostic,
                    });
                }
                VideoSourceEvent::Error(msg) => {
                    self.capture_diagnostic = Some(msg.clone());
                    self.events.try_emit(CoreEvent::Diagnostic { message: msg });
                }
            }
        }

        // Garante criação da sessão + init.mp4 assim que SPS/PPS forem observados.
        self.ensure_simulated_session_persisted()?;

        let mut published_ids = Vec::new();
        for sealed in sealed_segments {
            let published_id = self.publish_simulated_sealed_segment(&sealed, false)?;
            published_ids.push(published_id);
        }
        Ok(published_ids)
    }

    fn ensure_simulated_session_persisted(&mut self) -> Result<(), CoreError> {
        let Some(sim) = self.simulated.as_mut() else {
            return Ok(());
        };
        if sim.session_id.is_some() {
            return Ok(());
        }
        let Some(init) = sim.video_assembler.init_config() else {
            return Ok(());
        };
        let root = self
            .managed_root
            .clone()
            .ok_or_else(|| CoreError::InvalidState {
                message: "ManagedBufferRoot indisponível".to_string(),
            })?;
        let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
            message: "StoreIndex indisponível".to_string(),
        })?;
        let game = idx.upsert_game(&sim.exe_key, &sim.display_name)?;
        let req_key = generate_request_key_hex().map_err(|e| CoreError::Internal {
            message: e.to_string(),
        })?;
        let session = idx.create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: root.dir_string(),
            init_path: format!("pending-{req_key}"),
            init_bytes: 0,
            started_utc_ms: self.clock.now_utc_ms(),
            qpc_origin: self.clock.now_qpc(),
            qpc_frequency: self.clock.qpc_frequency(),
            width: init.width,
            height: init.height,
            config_hash: init.compute_config_hash_hex(),
        })?;
        SegmentWriter::new().write_session_init(idx, session.session_id, &root, &init)?;
        sim.session_id = Some(session.session_id);
        sim.config_hash = Some(init.compute_config_hash_bytes());
        Ok(())
    }

    fn publish_simulated_sealed_segment(
        &mut self,
        sealed: &crate::media::SealedVideoSegment,
        include_tail_audio: bool,
    ) -> Result<i64, CoreError> {
        let root = self
            .managed_root
            .clone()
            .ok_or_else(|| CoreError::InvalidState {
                message: "ManagedBufferRoot indisponível".to_string(),
            })?;
        let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
            message: "StoreIndex indisponível".to_string(),
        })?;
        let sim = self
            .simulated
            .as_mut()
            .ok_or_else(|| CoreError::InvalidState {
                message: "nenhuma sessão simulada ativa".to_string(),
            })?;
        let session_id = sim.session_id.ok_or_else(|| CoreError::InvalidState {
            message: "sessão simulada ainda sem init.mp4 (SPS/PPS ausentes)".to_string(),
        })?;
        let config_hash = sim.config_hash.ok_or_else(|| CoreError::InvalidState {
            message: "hash de configuração da sessão ausente".to_string(),
        })?;

        let report = self
            .retention
            .run_maintenance(idx, &self.config, &root, MAX_FRAGMENT_BYTES)?;
        if let Some(free) = report.free_bytes_observed {
            self.free_volume_bytes = free;
        }

        let awaiting = idx.list_awaiting_tail_exports_for_session(session_id)?;
        let pin_export_ids: Vec<i64> = awaiting
            .iter()
            .filter(|j| j.out_ms > sealed.start_ms && j.in_ms < sealed.end_ms)
            .map(|j| j.export_id)
            .collect();

        let (mut thumbs, future) = std::mem::take(&mut sim.pending_thumbnails)
            .into_iter()
            .partition::<Vec<_>, _>(|t| t.timestamp_ms < sealed.end_ms);
        sim.pending_thumbnails = future;
        thumbs.retain(|t| t.timestamp_ms >= sealed.start_ms);

        let published = publish_sealed_five_track_segment(
            &SegmentWriter::new(),
            idx,
            &root,
            session_id,
            sealed,
            &mut sim.audio_segmenter,
            include_tail_audio,
            sim.last_source_mask,
            config_hash,
            thumbs,
            pin_export_ids,
        )?;

        self.events.try_emit(CoreEvent::SegmentPublished {
            session_id,
            segment_id: published.segment_id,
            seq: sealed.seq,
            run_no: sealed.run_no,
            start_ms: sealed.start_ms,
            end_ms: sealed.end_ms,
            thumbnails_written: published.thumbnails_written,
        });
        Ok(published.segment_id)
    }

    fn handle_pause_simulated_session(
        &mut self,
        _reason: PauseReason,
    ) -> Result<CommandReply, CoreError> {
        let _ = self.poll_simulated_capture()?;
        let (sealed_opt, session_id, run_no) = {
            let sim = self
                .simulated
                .as_mut()
                .ok_or_else(|| CoreError::InvalidState {
                    message: "nenhuma sessão simulada ativa para pausar".to_string(),
                })?;
            if let Some(mut v) = sim.video_source.take() {
                v.stop();
            }
            if let Some(mut a) = sim.audio_source.take() {
                a.stop();
            }
            sim.paused = true;
            let sealed = sim
                .video_assembler
                .flush_open_segment()
                .map_err(|e| CoreError::Remux {
                    message: e.to_string(),
                })?;
            (
                sealed,
                sim.session_id.unwrap_or(0),
                sim.video_assembler.current_run_no(),
            )
        };
        let sealed_segment_id = if let Some(sealed) = sealed_opt {
            Some(self.publish_simulated_sealed_segment(&sealed, true)?)
        } else {
            None
        };
        if session_id > 0 {
            if let Some(idx) = self.index.as_mut() {
                idx.update_session_state(session_id, SessionDbState::Paused, None, None)?;
            }
            self.events.try_emit(CoreEvent::SessionStateChanged {
                session_id,
                state: "paused".to_string(),
                run_no,
            });
        }
        Ok(CommandReply::SimulatedSessionPaused {
            session_id,
            sealed_segment_id,
        })
    }

    fn handle_resume_simulated_session(
        &mut self,
        break_reason: BreakReason,
        video: Box<dyn VideoFrameSource>,
        audio: Box<dyn AudioFeedSource>,
    ) -> Result<CommandReply, CoreError> {
        let (session_id, run_no) = {
            let sim = self
                .simulated
                .as_mut()
                .ok_or_else(|| CoreError::InvalidState {
                    message: "nenhuma sessão simulada pausada para retomar".to_string(),
                })?;
            sim.video_assembler
                .notify_resume_from_pause(break_reason)
                .map_err(|e| CoreError::Remux {
                    message: e.to_string(),
                })?;
            sim.last_source_mask = audio.source_mask();
            sim.video_source = Some(video);
            sim.audio_source = Some(audio);
            sim.paused = false;
            (
                sim.session_id.unwrap_or(0),
                sim.video_assembler.current_run_no(),
            )
        };
        if session_id > 0 {
            if let Some(idx) = self.index.as_mut() {
                idx.update_session_state(session_id, SessionDbState::Recording, None, None)?;
            }
            self.events.try_emit(CoreEvent::SessionStateChanged {
                session_id,
                state: "recording".to_string(),
                run_no,
            });
        }
        let _ = self.poll_simulated_capture()?;
        Ok(CommandReply::SimulatedSessionResumed { session_id, run_no })
    }

    fn handle_stop_simulated_session(&mut self) -> Result<CommandReply, CoreError> {
        let _ = self.poll_simulated_capture()?;
        let (sealed_opt, session_id, run_no) = {
            let sim = self
                .simulated
                .as_mut()
                .ok_or_else(|| CoreError::InvalidState {
                    message: "nenhuma sessão simulada ativa para encerrar".to_string(),
                })?;
            if let Some(mut v) = sim.video_source.take() {
                v.stop();
            }
            if let Some(mut a) = sim.audio_source.take() {
                a.stop();
            }
            let sealed = sim
                .video_assembler
                .flush_open_segment()
                .map_err(|e| CoreError::Remux {
                    message: e.to_string(),
                })?;
            (
                sealed,
                sim.session_id.unwrap_or(0),
                sim.video_assembler.current_run_no(),
            )
        };
        let sealed_segment_id = if let Some(sealed) = sealed_opt {
            Some(self.publish_simulated_sealed_segment(&sealed, true)?)
        } else {
            None
        };
        self.simulated = None;
        if session_id > 0 {
            if let Some(idx) = self.index.as_mut() {
                idx.update_session_state(
                    session_id,
                    SessionDbState::Closed,
                    Some(self.clock.now_utc_ms()),
                    Some("normal"),
                )?;
            }
            self.events.try_emit(CoreEvent::SessionStateChanged {
                session_id,
                state: "closed".to_string(),
                run_no,
            });
        }
        Ok(CommandReply::SimulatedSessionStopped {
            session_id,
            sealed_segment_id,
        })
    }

    fn handle_simulated_save_last(
        &mut self,
        duration_ms: u64,
        explicit_request_key: Option<String>,
        local_path: String,
        mode: ExportMode,
        max_video_pts_90k: Option<u64>,
    ) -> Result<CommandReply, CoreError> {
        self.ensure_not_swapping_buffer()?;
        let _ = self.poll_simulated_capture()?;
        let root = self
            .managed_root
            .clone()
            .ok_or_else(|| CoreError::InvalidState {
                message: "ManagedBufferRoot indisponível".to_string(),
            })?;
        let idx = self.index.as_mut().ok_or_else(|| CoreError::InvalidState {
            message: "StoreIndex indisponível".to_string(),
        })?;
        let sim = self
            .simulated
            .as_ref()
            .ok_or_else(|| CoreError::InvalidState {
                message: "nenhuma sessão simulada ativa para SaveLast".to_string(),
            })?;
        let session_id = sim.session_id.ok_or_else(|| CoreError::InvalidState {
            message: "sessão simulada aguardando primeiro IDR".to_string(),
        })?;
        let ready = idx.list_ready_segments_for_session(session_id)?;
        let out_ms = match max_video_pts_90k {
            Some(pts) => (pts / 90).max(1),
            None => ready.last().map(|s| s.end_ms).unwrap_or(duration_ms).max(1),
        };
        let in_ms = out_ms.saturating_sub(duration_ms);
        let ready_segment_ids = select_ready_segment_ids_for_save_last(&ready, in_ms, out_ms);
        let request_key = match explicit_request_key {
            Some(k) if !k.trim().is_empty() => k,
            _ => generate_request_key_hex().map_err(|e| CoreError::Internal {
                message: e.to_string(),
            })?,
        };
        let now_utc = self.clock.now_utc_ms();
        let rec = idx.create_save_last_export(&CreateSaveLastParams {
            request_key: request_key.clone(),
            session_id,
            game_name: sim.display_name.clone(),
            in_ms,
            out_ms,
            mode,
            local_path,
            created_utc_ms: now_utc,
            ready_segment_ids,
            tail_snapshot_path: None,
        })?;
        let tail_snapshot_path = finalize_save_last_with_open_tail(
            &SegmentWriter::new(),
            idx,
            &root,
            rec.export_id,
            &sim.video_assembler,
            &sim.audio_segmenter,
            max_video_pts_90k,
            sim.last_source_mask,
            now_utc,
        )?;
        let pinned_segment_ids = idx.get_export_pinned_segment_ids(rec.export_id)?;
        self.last_save_last_seconds = Some((duration_ms.div_ceil(1_000)).max(1) as u32);
        self.events.try_emit(CoreEvent::ExportUpdated {
            export_id: rec.export_id,
            state: "queued".to_string(),
        });
        Ok(CommandReply::SaveLastJobCreated {
            export_id: rec.export_id,
            request_key: rec.request_key,
            pinned_segment_ids,
            tail_snapshot_path,
        })
    }

    fn shutdown_cleanup(
        &mut self,
        cmd_rx: &mpsc::Receiver<EngineEnvelope>,
    ) -> ShutdownReport {
        let mut drained_commands = 0usize;
        while let Ok(env) = cmd_rx.try_recv() {
            drained_commands = drained_commands.saturating_add(1);
            let _ = env.reply_tx.send(Err(CoreError::ShutdownInProgress));
        }

        let closed_session_id = if self.simulated.is_some() {
            let sid = self.simulated.as_ref().and_then(|s| s.session_id);
            let _ = self.handle_stop_simulated_session();
            sid
        } else {
            None
        };

        let released_plans = if let Some(idx) = self.index.as_mut() {
            let n = self.retention.plans_mut().on_ui_disconnected(idx).unwrap_or(0);
            let _ = idx.checkpoint_passive();
            n
        } else {
            0
        };

        self.sync_snapshot();
        self.events.try_emit(CoreEvent::EngineStopped {
            storage_generation: self.storage_generation,
        });
        self.events.shutdown();

        ShutdownReport {
            drained_commands,
            closed_session_id,
            released_plans,
            dropped_events: self.events.dropped_count(),
            storage_generation: self.storage_generation,
        }
    }
}

/// Motor principal agnóstico de shell/UI do Izanagi (Spec §2.2).
pub struct IzanagiEngine {
    handle: CoreHandle,
    shutdown_flag: Arc<AtomicBool>,
    test_pause_gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    worker: Option<JoinHandle<ShutdownReport>>,
    #[cfg(windows)]
    capture_worker: Option<JoinHandle<()>>,
}

impl IzanagiEngine {
    pub fn start(
        options: EngineOptions,
        event_sink: Arc<dyn EventSink>,
    ) -> Result<Self, CoreError> {
        let clock = options
            .clock
            .unwrap_or_else(|| Arc::new(SystemClock::new()));
        let volume_provider = options
            .volume_provider
            .unwrap_or_else(|| Arc::new(OsVolumeSpaceProvider));
        validate_shortcut_bindings(&options.shortcuts).map_err(|c| CoreError::ShortcutConflict {
            label: c.label,
            reason: c.reason,
        })?;

        let mut config = match options.initial_config {
            Some(c) => c,
            None => match options.config_path.as_ref() {
                Some(path) if path.try_exists().map_err(|e| CoreError::Storage { message: e.to_string() })? =>
                    AppConfig::load_from_file(path)?,
                _ => AppConfig::default(),
            },
        };
        config.normalize();
        config.validate()?;

        if let Some(path) = &options.config_path {
            if !path.try_exists().map_err(|e| CoreError::Storage { message: e.to_string() })? {
                config.save_atomic(path)?;
            }
        }
        let managed_root = match options.managed_root {
            Some(root) => Some(root),
            None if options.db_path.is_some() || options.config_path.is_some() => {
                std::fs::create_dir_all(&config.buffer_root).map_err(|e| CoreError::Storage {
                    message: e.to_string(),
                })?;
                Some(ManagedBufferRoot::configured(&config.buffer_root, options.home_dir.as_deref())?)
            }
            None => None,
        };

        let db_path = options
            .db_path
            .clone()
            .or_else(|| managed_root.as_ref().map(|r| r.dir().join("index.sqlite")));
        let index = match db_path.as_ref() {
            Some(path) => Some(StoreIndex::open(path)?),
            None => Some(StoreIndex::open_in_memory()?),
        };

        if let (Some(path), Some(root)) = (&db_path, &managed_root) {
            crate::store::recover_store(
                path, root,
                &crate::store::RecoveryOptions::for_boot(clock.now_utc_ms())
                    .with_export_root(config.export_root.clone()),
            )?;
        }

        let free_volume_bytes = match options.initial_free_volume_bytes {
            Some(v) => v,
            None => managed_root
                .as_ref()
                .and_then(|r| volume_provider.query_free_bytes(r.dir()).ok())
                .unwrap_or(50 * GB_DECIMAL),
        };

        let events = EventDispatcher::start(event_sink)?;
        let initial_snapshot = Snapshot {
            protocol_version: PROTOCOL_VERSION,
            config_revision: config.revision,
            recording_active: config.auto_record_on_start,
            active_plan_count: 0,
            active_export_ids: Vec::new(),
            discord_rpc_compiled: DISCORD_RPC_COMPILED,
            drive_compiled: DRIVE_COMPILED,
            last_save_last_seconds: None,
            capture_diagnostic: None,
            managed_bytes: 0,
            free_volume_bytes,
            active_session_id: None,
            active_game_name: None,
            active_session_state: Some(if config.auto_record_on_start {
                "armed".to_string()
            } else {
                "disarmed".to_string()
            }),
            pending_suggested_game: None,
            ready_segments_count: 0,
            latest_segment_id: 0,
            storage_generation: 0,
            buffer_root: config.buffer_root.clone(),
            export_root: config.export_root.clone(),
        };

        let snapshot_cache = Arc::new(RwLock::new(initial_snapshot));
        let reader_binding = Arc::new(RwLock::new(MediaReaderBinding {
            storage_generation: 0,
            db_path: db_path.clone(),
            managed_root: managed_root.clone(),
        }));

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<EngineEnvelope>(COMMAND_QUEUE_CAPACITY);
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let worker_shutdown = Arc::clone(&shutdown_flag);
        let pause_gate = options.test_pause_gate.clone();
        let worker_pause_gate = options.test_pause_gate;

        let active_mic_telemetry = Arc::new(ActiveMicTelemetry::new());

        #[cfg(windows)]
        let (native_shared, capture_worker) = if options.enable_native_capture {
            if let (Some(db_ref), Some(root_ref)) = (db_path.as_ref(), managed_root.as_ref()) {
                let shared = Arc::new(NativeRuntimeShared {
                    shutdown_flag: Arc::clone(&shutdown_flag),
                    reader_binding: Arc::clone(&reader_binding),
                    snapshot_cache: Arc::clone(&snapshot_cache),
                    active_mic_telemetry: Arc::clone(&active_mic_telemetry),
                    event_tx: events.clone_sender(),
                    controls: Mutex::new(NativeControls {
                        recording_active: config.auto_record_on_start,
                        config: config.clone(),
                        pending_saves: Vec::new(),
                        pending_confirmations: Vec::new(),
                    }),
                    feedback: Mutex::new(NativeFeedback::default()),
                });
                let capture_index = StoreIndex::open(db_ref)?;
                let capture_root = root_ref.clone();
                let capture_cfg = config.clone();
                let caps = crate::capture::probe_capabilities();
                let audio_mode = crate::audio::resolve_audio_capture_mode(&caps);
                let bridge: Arc<dyn crate::engine::runtime::RuntimeControlBridge> =
                    Arc::new(NativeRuntimeBridge(Arc::clone(&shared)));
                let cw = thread::Builder::new()
                    .name("izanagi-native-capture".to_string())
                    .spawn(move || {
                        let _foreground_hook = crate::engine::foreground::Hook::install();
                        if let Err(err) = crate::engine::runtime::record(
                            capture_index,
                            capture_root,
                            bridge,
                            capture_cfg,
                            audio_mode,
                        ) {
                            crate::logging::log(format!(
                                "Loop nativo de captura encerrado com erro: {err}"
                            ));
                        }
                    })
                    .map_err(|e| CoreError::Internal {
                        message: format!("falha ao iniciar thread de captura nativa: {e}"),
                    })?;
                (Some(shared), Some(cw))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let mut runtime = EngineRuntimeState {
            retention: RetentionEngine::new(Arc::clone(&clock), Arc::clone(&volume_provider)),
            clock,
            volume_provider,
            recording_active: config.auto_record_on_start,
            config,
            config_path: options.config_path,
            home_dir: options.home_dir,
            fixed_db_path: options.db_path,
            db_path,
            managed_root,
            index,
            shortcuts: options.shortcuts,
            storage_generation: 0,
            buffer_swap_in_progress: false,
            running_export_id: None,
            last_save_last_seconds: None,
            capture_diagnostic: None,
            free_volume_bytes,
            pending_suggested_game: None,
            simulated: None,
            events,
            snapshot_cache: Arc::clone(&snapshot_cache),
            reader_binding: Arc::clone(&reader_binding),
            #[cfg(windows)]
            native_shared,
        };
        runtime.sync_snapshot();

        let worker = thread::Builder::new()
            .name("izanagi-core-engine".to_string())
            .spawn(move || {
                let mut last_poll = Instant::now();
                #[cfg(windows)]
                let mut last_native_poll = Instant::now();
                loop {
                    if worker_shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(gate) = worker_pause_gate.as_ref() {
                        let (lock, cvar) = &**gate;
                        if let Ok(mut paused) = lock.lock() {
                            while *paused && !worker_shutdown.load(Ordering::Acquire) {
                                let (next, _) = cvar
                                    .wait_timeout(paused, Duration::from_millis(10))
                                    .unwrap_or_else(|e| e.into_inner());
                                paused = next;
                            }
                        }
                    }
                    if worker_shutdown.load(Ordering::Acquire) {
                        break;
                    }

                    match cmd_rx.recv_timeout(Duration::from_millis(15)) {
                        Ok(env) => {
                            if worker_shutdown.load(Ordering::Acquire) {
                                let _ = env.reply_tx.send(Err(CoreError::ShutdownInProgress));
                                break;
                            }
                            let reply = runtime.handle_command(env.command);
                            let _ = env.reply_tx.send(reply);
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if runtime.simulated.is_some()
                                && last_poll.elapsed() >= Duration::from_millis(15)
                            {
                                let _ = runtime.poll_simulated_capture();
                                runtime.sync_snapshot();
                                last_poll = Instant::now();
                            }
                            #[cfg(windows)]
                            if runtime.native_shared.is_some()
                                && last_native_poll.elapsed() >= Duration::from_millis(100)
                            {
                                runtime.poll_native_queued_exports();
                                runtime.sync_snapshot();
                                last_native_poll = Instant::now();
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                runtime.shutdown_cleanup(&cmd_rx)
            })
            .map_err(|e| CoreError::Internal {
                message: format!("falha ao iniciar thread do motor: {e}"),
            })?;

        let handle = CoreHandle {
            cmd_tx,
            shutdown_flag: Arc::clone(&shutdown_flag),
            snapshot_cache,
            media_reader: MediaReader {
                binding: reader_binding,
            },
            active_mic_telemetry,
        };

        Ok(Self {
            handle,
            shutdown_flag,
            test_pause_gate: pause_gate,
            worker: Some(worker),
            #[cfg(windows)]
            capture_worker,
        })
    }

    pub fn handle(&self) -> CoreHandle {
        self.handle.clone()
    }

    /// Encerra o motor por sinalização fora de banda (nunca bloqueia nem sofre deadlock sob fila cheia).
    pub fn shutdown(mut self) -> Result<ShutdownReport, CoreError> {
        self.signal_shutdown();
        #[cfg(windows)]
        if let Some(cw) = self.capture_worker.take() {
            let _ = cw.join();
        }
        match self.worker.take() {
            Some(handle) => handle.join().map_err(|_| CoreError::Internal {
                message: "thread principal do motor encerrou em pânico".to_string(),
            }),
            None => Ok(ShutdownReport {
                drained_commands: 0,
                closed_session_id: None,
                released_plans: 0,
                dropped_events: 0,
                storage_generation: self.handle.media_reader.storage_generation(),
            }),
        }
    }

    fn signal_shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Release);
        if let Some(gate) = self.test_pause_gate.as_ref() {
            let (lock, cvar) = &**gate;
            if let Ok(mut paused) = lock.lock() {
                *paused = false;
                cvar.notify_all();
            }
        }
    }
}

impl Drop for IzanagiEngine {
    fn drop(&mut self) {
        self.signal_shutdown();
        #[cfg(windows)]
        if let Some(cw) = self.capture_worker.take() {
            let _ = cw.join();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}
