use crate::audio::microphone::{ActiveMicTelemetry, OnDemandMicMeter};
use crate::daemon::actor::BreakReason;
use crate::daemon::clock::{Clock, SystemClock};
use crate::daemon::config::{AppConfig, ConfigPatch};
use crate::daemon::shortcuts::ShortcutBinding;
use crate::detect::rules::{normalize_exe_key, CatalogGameRule};
use crate::media::{
    hex_to_32_bytes, parse_and_verify_fragment_m4s, plan_remux_selection, AudioFragmentSegmenter,
    AudioTrimMap, MultiRunStrategy, RemuxError, RemuxOutputReport, RemuxSourceFragment,
    VideoFragmentAssembler,
};
use crate::store::index::{
    CreateExportPlanParams, CreateSaveLastParams, ExportDbState, ExportMode, ExportOutcomeRecord,
    ExportRecord, GameRecord, SegmentDbState, SegmentRecord, StoreError, StoreIndex,
    ThumbnailCursor, TimelineCursor, TimelineSegmentEntry,
};
use crate::store::retention::{
    MonotonicPlanRegistry, OsVolumeSpaceProvider, VolumeSpaceProvider, DEFAULT_PLAN_TTL_MS,
};
use crate::store::writer::{
    remove_tail_snapshot, ManagedBufferRoot, SaveLastTailSnapshotRequest, SegmentWriter,
};
use crate::{generate_request_key_hex, generate_uuid_v4, PROTOCOL_VERSION};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Limite rígido de payload JSON por quadro IPC (1 MiB) para evitar alocação abusiva.
pub const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;
/// Orçamento seguro de Base64 por resposta `PreviewBatch` para manter o quadro JSON bem abaixo de 1 MiB.
pub const MAX_PREVIEW_BATCH_BASE64_BYTES: usize = 700 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionalService {
    Discord,
    GoogleDrive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcErrorCode {
    Unsupported,
    Unauthorized,
    ProtocolMismatch,
    ForegroundHandoffRequired,
    InvalidState,
    NotFound,
    Expired,
    InvalidRequest,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcError {
    pub code: IpcErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
}

impl IpcError {
    pub fn unsupported(feature: &str, message: impl Into<String>) -> Self {
        Self {
            code: IpcErrorCode::Unsupported,
            message: message.into(),
            feature: Some(feature.to_string()),
        }
    }

    pub fn new(code: IpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            feature: None,
        }
    }
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.feature {
            Some(feat) => write!(f, "{:?} (feature `{feat}`): {}", self.code, self.message),
            None => write!(f, "{:?}: {}", self.code, self.message),
        }
    }
}

impl std::error::Error for IpcError {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcCommand {
    /// Handshake obrigatório no início de cada conexão do Named Pipe.
    /// O PID real do cliente é obtido pelo servidor diretamente do kernel (`GetNamedPipeClientProcessId`).
    Hello {
        protocol_version: u32,
        auth_token: String,
    },
    Ping,
    GetStatus,
    /// Confirma a exibição de uma janela para o pedido. Zero sonda o suporte.
    UiWindowStatus {
        request_count: u64,
    },
    /// Solicita abertura/foco depois da tentativa de AllowSetForegroundWindow.
    /// O iniciador pode solicitar a exibição mesmo se o Windows negar foco.
    OpenUi {
        foreground_allowed: bool,
    },
    ToggleRecording,
    SaveLast {
        seconds: u32,
        #[serde(default)]
        upload: bool,
    },
    /// Consulta paginada da linha do tempo por janela UTC `[from_utc_ms, to_utc_ms)` (B9, até 500 itens).
    QueryTimeline {
        from_utc_ms: i64,
        to_utc_ms: i64,
        #[serde(default)]
        cursor: Option<TimelineCursor>,
        #[serde(default)]
        limit: u32,
    },
    /// Lista descritores de miniaturas 160×90 da sessão no intervalo `[from_ms, to_ms)` (até 128 por página).
    ListThumbnails {
        session_id: i64,
        from_ms: u64,
        to_ms: u64,
        #[serde(default)]
        cursor: Option<ThumbnailCursor>,
        #[serde(default)]
        limit: u32,
    },
    /// Lê miniaturas JPEG em lote pelo daemon (único leitor) e devolve em Base64 ou `Gone` por item (<= 1 MiB).
    PreviewBatch {
        thumbnail_ids: Vec<i64>,
    },
    /// Retorna caminhos absolutos de `init.mp4` e segmentos `.m4s` `ready` da sessão para preview H.264 na UI.
    GetSessionMediaLayout {
        session_id: i64,
    },
    /// Lista fila e histórico recente de jobs de exportação.
    ListExports {
        #[serde(default)]
        limit: u32,
    },
    /// Obtém configuração atual, atalhos, jogos conhecidos e métricas de volume para o estimador de orçamento.
    GetConfig,
    /// Aplica patch validado de configuração com controle otimista de revisão (`expected_revision`).
    SetConfig {
        expected_revision: u64,
        patch: ConfigPatch,
    },
    /// Confirma, bloqueia ou ignora um jogo inédito detectado em tela cheia.
    ResolveSuggestedGame {
        exe_key: String,
        display_name: String,
        action: SuggestedGameAction,
    },
    CreateExportPlan {
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        segment_ids: Vec<i64>,
        #[serde(default)]
        ttl_ms: Option<u64>,
    },
    ConfirmExportPlan {
        plan_id: String,
        request_key: String,
        #[serde(default)]
        upload: bool,
    },
    /// Planejamento completo B8: inspeciona os segmentos `ready` da sessão, ajusta o início ao
    /// keyframe IDR anterior ou igual, reserva pins atomicamente e devolve o intervalo real.
    PlanExport {
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        #[serde(default)]
        strategy: MultiRunStrategy,
        #[serde(default)]
        request_key: Option<String>,
        #[serde(default)]
        ttl_ms: Option<u64>,
    },
    /// Cancela um plano `planning` (via `DELETE`) ou um job `awaiting_tail`/`queued`/`remuxing`
    /// (transição para `cancelled`, liberando pins e removendo snapshot temporário de cauda).
    CancelExport {
        export_id: i64,
    },
    /// Inicia um job `SaveLast` persistindo `state='awaiting_tail'` e pinando os segmentos `ready`
    /// já existentes no intervalo `[in_ms, out_ms)` de forma idempotente por `request_key`.
    StartSaveLast {
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        #[serde(default)]
        request_key: Option<String>,
        #[serde(default)]
        upload: bool,
    },
    /// Executa o remux sem recodificação de um job já confirmado (`queued -> remuxing -> local_ready`).
    ExecuteExport {
        export_id: i64,
        #[serde(default)]
        strategy: MultiRunStrategy,
    },
    /// Libera um plano `planning` não confirmado via `DELETE` no SQLite (Revisão 2.1).
    ReleasePlan {
        export_id: i64,
    },
    /// Drena todos os planos `planning` não confirmados (usado no `WM_CLOSE` / "Enviar à bandeja").
    ReleaseAllUnconfirmedPlans,
    /// Solicita encerramento do daemon; só permitido quando `allow_exit == true`.
    ShutdownDaemon {
        allow_exit: bool,
    },
    /// Comandos de fronteira de features opcionais (`discord-rpc` / `drive` — Revisão 2.1).
    Voice {
        action: String,
    },
    Connect {
        service: OptionalService,
    },
    Disconnect {
        service: OptionalService,
    },
    RetryUpload {
        export_id: i64,
    },
    /// Heartbeat sob demanda do teste de volume do microfone (VU meter em Configurações).
    MicTestHeartbeat {
        active: bool,
    },
}

/// Ação do usuário para um executável inédito sugerido pela heurística de tela cheia.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedGameAction {
    AllowAndRecord,
    Block,
    Ignore,
}

/// Informações sobre um jogo inédito aguardando confirmação explícita na UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedGameInfo {
    pub exe_key: String,
    pub display_name: String,
    #[serde(default)]
    pub has_graphics_dll: bool,
    #[serde(default)]
    pub has_audio_activity: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcEnvelope {
    pub id: u64,
    pub command: IpcCommand,
}

/// Descritor leve de uma miniatura 160×90 retornado por `ListThumbnails` (seção 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbnailDescriptor {
    pub thumbnail_id: i64,
    pub segment_id: i64,
    pub session_id: i64,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
}

/// Referência de um segmento `.m4s` pronto resolvida pelo daemon para decodificação sob demanda do preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSegmentMedia {
    pub segment_id: i64,
    pub seq: u32,
    pub run_no: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub abs_path: String,
}

/// Item individual retornado por `PreviewBatch`: JPEG em Base64 ou `Gone` caso já tenha expirado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PreviewBatchItem {
    Ready {
        thumbnail_id: i64,
        width: u32,
        height: u32,
        jpeg_base64: String,
    },
    Gone {
        thumbnail_id: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusSnapshot {
    pub protocol_version: u32,
    pub daemon_pid: u32,
    pub recording_active: bool,
    pub ui_open_requests: u64,
    pub active_plan_count: usize,
    pub allow_exit: bool,
    pub discord_rpc_compiled: bool,
    pub drive_compiled: bool,
    pub last_save_last_seconds: Option<u32>,
    #[serde(default)]
    pub wgc_yellow_border_mandatory: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_diagnostic: Option<String>,
    #[serde(default)]
    pub process_loopback_reduced: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_loopback_reason: Option<String>,
    #[serde(default)]
    pub managed_bytes: u64,
    #[serde(default)]
    pub free_volume_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_game_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_exe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detection_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_suggested_game: Option<SuggestedGameInfo>,
    #[serde(default)]
    pub ready_segments_count: u64,
    #[serde(default)]
    pub latest_segment_id: i64,
    #[serde(default)]
    pub storage_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IpcResponsePayload {
    HelloAck {
        protocol_version: u32,
        daemon_pid: u32,
        client_pid: u32,
    },
    Pong {
        protocol_version: u32,
    },
    Status(DaemonStatusSnapshot),
    UiWindowStatus {
        visible: bool,
    },
    UiOpenAccepted {
        daemon_pid: u32,
        request_count: u64,
    },
    RecordingToggled {
        recording_active: bool,
    },
    SaveLastAccepted {
        seconds: u32,
        upload: bool,
    },
    TimelinePage {
        items: Vec<TimelineSegmentEntry>,
        next_cursor: Option<TimelineCursor>,
        has_more: bool,
    },
    ThumbnailsPage {
        items: Vec<ThumbnailDescriptor>,
        next_cursor: Option<ThumbnailCursor>,
        has_more: bool,
    },
    PreviewBatch {
        items: Vec<PreviewBatchItem>,
        truncated: bool,
    },
    SessionMediaLayout {
        session_id: i64,
        init_abs_path: String,
        width: u32,
        height: u32,
        segments: Vec<SessionSegmentMedia>,
    },
    ExportsList {
        items: Vec<ExportOutcomeRecord>,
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
    },
    ExportPlanCreated {
        export_id: i64,
        plan_id: String,
        request_key: String,
    },
    ExportPlanned {
        export_id: i64,
        plan_id: String,
        request_key: String,
        requested_in_ms: u64,
        requested_out_ms: u64,
        actual_in_ms: u64,
        actual_out_ms: u64,
        compacted_pause_ms: u64,
        run_count: usize,
        pinned_segment_ids: Vec<i64>,
        estimated_output_bytes: u64,
        requires_multi_run_confirmation: bool,
    },
    ExportPlanConfirmed {
        export_id: i64,
        upload: bool,
    },
    ExportCancelled {
        export_id: i64,
        deleted_planning_row: bool,
        tail_snapshot_removed: bool,
    },
    SaveLastJobCreated {
        export_id: i64,
        request_key: String,
        pinned_segment_ids: Vec<i64>,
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
    ShutdownAccepted,
    OptionalFeatureAccepted {
        feature: String,
        detail: String,
    },
    MicTestLevel {
        active: bool,
        peak_linear: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default)]
        using_active_recording: bool,
    },
    Error(IpcError),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponse {
    pub id: u64,
    pub payload: IpcResponsePayload,
}

impl IpcResponse {
    pub fn ok(id: u64, payload: IpcResponsePayload) -> Self {
        Self { id, payload }
    }

    pub fn err(id: u64, error: IpcError) -> Self {
        Self {
            id,
            payload: IpcResponsePayload::Error(error),
        }
    }

    pub fn error_code(&self) -> Option<IpcErrorCode> {
        match &self.payload {
            IpcResponsePayload::Error(e) => Some(e.code),
            _ => None,
        }
    }
}

/// Estado por conexão de cliente no servidor Named Pipe.
#[derive(Debug, Clone)]
pub struct IpcSessionState {
    authenticated: bool,
    launcher: bool,
    client_pid: u32,
}

impl IpcSessionState {
    pub fn new(client_pid: u32) -> Self {
        Self {
            authenticated: false,
            launcher: false,
            client_pid,
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    pub fn client_pid(&self) -> u32 {
        self.client_pid
    }
}

/// Codifica uma mensagem JSON com prefixo little-endian de 4 bytes validando o limite máximo.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, IpcError> {
    let payload = serde_json::to_vec(value).map_err(|e| {
        IpcError::new(
            IpcErrorCode::Internal,
            format!("erro ao serializar IPC: {e}"),
        )
    })?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            format!(
                "quadro IPC excede o limite ({} > {MAX_IPC_FRAME_BYTES} bytes)",
                payload.len()
            ),
        ));
    }
    let len = u32::try_from(payload.len())
        .map_err(|_| IpcError::new(IpcErrorCode::InvalidRequest, "quadro IPC grande demais"))?;
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&len.to_le_bytes());
    framed.extend_from_slice(&payload);
    Ok(framed)
}

/// Decodifica o corpo JSON de um quadro já desenquadrado.
pub fn decode_frame<T: for<'de> Deserialize<'de>>(payload: &[u8]) -> Result<T, IpcError> {
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            format!(
                "quadro IPC recebido excede o limite ({} > {MAX_IPC_FRAME_BYTES} bytes)",
                payload.len()
            ),
        ));
    }
    serde_json::from_slice(payload).map_err(|e| {
        IpcError::new(
            IpcErrorCode::InvalidRequest,
            format!("quadro IPC JSON inválido: {e}"),
        )
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

struct ControlState {
    pending_saves: VecDeque<(u32, i64)>,
    pending_game_confirmations: VecDeque<(String, String)>,
    running: Option<(i64, Arc<AtomicBool>)>,
    config_file: Option<PathBuf>,
    home_dir: Option<PathBuf>,
    fixed_db_path: Option<PathBuf>,
    db_path: Option<PathBuf>,
    storage_generation: u64,
    ui_pid: Option<u32>,
    managed_root: Option<ManagedBufferRoot>,
    clock: Arc<dyn Clock>,
    config: AppConfig,
    shortcuts: Vec<ShortcutBinding>,
    recording_active: bool,
    ui_visible_through: u64,
    ui_open_requests: u64,
    last_save_last_seconds: Option<u32>,
    wgc_yellow_border_mandatory: bool,
    capture_diagnostic: Option<String>,
    process_loopback_reduced: bool,
    process_loopback_reason: Option<String>,
    free_volume_bytes: u64,
    active_game_name: Option<String>,
    active_session_state: Option<String>,
    foreground_exe: Option<String>,
    detection_status: Option<String>,
    pending_suggested_game: Option<SuggestedGameInfo>,
    active_mic_telemetry: Arc<ActiveMicTelemetry>,
    mic_meter: OnDemandMicMeter,
    mic_test_last_heartbeat: Option<Instant>,
}

struct StoreState {
    store: Option<StoreIndex>,
    plans: MonotonicPlanRegistry,
}

fn ipc_command_label(cmd: &IpcCommand) -> &'static str {
    match cmd {
        IpcCommand::Hello { .. } => "Hello",
        IpcCommand::Ping => "Ping",
        IpcCommand::GetStatus => "GetStatus",
        IpcCommand::UiWindowStatus { .. } => "UiWindowStatus",
        IpcCommand::OpenUi { .. } => "OpenUi",
        IpcCommand::ToggleRecording => "ToggleRecording",
        IpcCommand::SaveLast { .. } => "SaveLast",
        IpcCommand::QueryTimeline { .. } => "QueryTimeline",
        IpcCommand::ListThumbnails { .. } => "ListThumbnails",
        IpcCommand::PreviewBatch { .. } => "PreviewBatch",
        IpcCommand::GetSessionMediaLayout { .. } => "GetSessionMediaLayout",
        IpcCommand::ListExports { .. } => "ListExports",
        IpcCommand::GetConfig => "GetConfig",
        IpcCommand::SetConfig { .. } => "SetConfig",
        IpcCommand::ResolveSuggestedGame { .. } => "ResolveSuggestedGame",
        IpcCommand::CreateExportPlan { .. } => "CreateExportPlan",
        IpcCommand::ConfirmExportPlan { .. } => "ConfirmExportPlan",
        IpcCommand::PlanExport { .. } => "PlanExport",
        IpcCommand::CancelExport { .. } => "CancelExport",
        IpcCommand::StartSaveLast { .. } => "StartSaveLast",
        IpcCommand::ExecuteExport { .. } => "ExecuteExport",
        IpcCommand::ReleasePlan { .. } => "ReleasePlan",
        IpcCommand::ReleaseAllUnconfirmedPlans => "ReleaseAllUnconfirmedPlans",
        IpcCommand::ShutdownDaemon { .. } => "ShutdownDaemon",
        IpcCommand::Voice { .. } => "Voice",
        IpcCommand::Connect { .. } => "Connect",
        IpcCommand::Disconnect { .. } => "Disconnect",
        IpcCommand::RetryUpload { .. } => "RetryUpload",
        IpcCommand::MicTestHeartbeat { .. } => "MicTestHeartbeat",
    }
}

/// Roteador IPC do daemon: autentica conexões, aplica fronteira de features opcionais
/// e sincroniza operações de planos `planning` (`DELETE` no SQLite), remux B8, timeline/preview B9 e `allow_exit`.
///
/// Separação estrita de locks (anti-travamento do loop de captura):
/// - `control`: apenas estado em RAM (config, flags de captura, fila `SaveLast`, diagnóstico, microfone).
///   NUNCA fica retido durante consultas SQLite ou E/S de disco.
/// - `store`: apenas conexão `StoreIndex` + registro `MonotonicPlanRegistry`.
///   NUNCA fica retido durante leitura de `.m4s`/JPEG ou `plan_remux_selection`.
/// - Nunca adquirir `control` e `store` simultaneamente (zero risco de deadlock).
pub struct IpcRouter {
    auth_token: String,
    daemon_pid: u32,
    allow_exit: Arc<AtomicBool>,
    control: Mutex<ControlState>,
    store: Mutex<StoreState>,
}

impl IpcRouter {
    pub fn new(
        auth_token: impl Into<String>,
        store: Option<StoreIndex>,
        clock: Arc<dyn Clock>,
        allow_exit: Arc<AtomicBool>,
    ) -> Self {
        let plans = MonotonicPlanRegistry::new(Arc::clone(&clock));
        Self {
            auth_token: auth_token.into(),
            daemon_pid: std::process::id(),
            allow_exit,
            control: Mutex::new(ControlState {
                pending_saves: Default::default(),
                pending_game_confirmations: Default::default(),
                running: None,
                config_file: None,
                home_dir: None,
                fixed_db_path: None,
                db_path: None,
                storage_generation: 0,
                ui_pid: None,
                managed_root: None,
                clock,
                config: AppConfig::default(),
                shortcuts: ShortcutBinding::default_mvp_bindings(),
                recording_active: false,
                ui_visible_through: 0,
                ui_open_requests: 0,
                last_save_last_seconds: None,
                wgc_yellow_border_mandatory: false,
                capture_diagnostic: None,
                process_loopback_reduced: false,
                process_loopback_reason: None,
                free_volume_bytes: 50 * crate::daemon::config::GB_DECIMAL,
                active_game_name: None,
                active_session_state: None,
                foreground_exe: None,
                detection_status: None,
                pending_suggested_game: None,
                active_mic_telemetry: Arc::new(ActiveMicTelemetry::new()),
                mic_meter: OnDemandMicMeter::new(),
                mic_test_last_heartbeat: None,
            }),
            store: Mutex::new(StoreState { store, plans }),
        }
    }

    pub fn with_managed_root(self, managed_root: ManagedBufferRoot) -> Self {
        self.set_managed_root(Some(managed_root));
        self
    }

    pub fn set_managed_root(&self, managed_root: Option<ManagedBufferRoot>) {
        if let Ok(mut guard) = self.control.lock() {
            guard.managed_root = managed_root;
        }
    }

    pub fn with_system_clock(
        auth_token: impl Into<String>,
        store: Option<StoreIndex>,
        allow_exit: Arc<AtomicBool>,
    ) -> Self {
        Self::new(auth_token, store, Arc::new(SystemClock::new()), allow_exit)
    }

    pub fn daemon_pid(&self) -> u32 {
        self.daemon_pid
    }

    pub fn allow_exit_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.allow_exit)
    }

    pub fn with_store<F, R>(&self, f: F) -> Result<R, IpcError>
    where
        F: FnOnce(&mut StoreIndex, &mut MonotonicPlanRegistry) -> R,
    {
        let mut guard = self
            .store
            .lock()
            .map_err(|_| IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"))?;
        let StoreState { store, plans } = &mut *guard;
        let index = store
            .as_mut()
            .ok_or_else(|| IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"))?;
        Ok(f(index, plans))
    }

    pub fn active_mic_telemetry(&self) -> Arc<ActiveMicTelemetry> {
        self.control
            .lock()
            .map(|g| Arc::clone(&g.active_mic_telemetry))
            .unwrap_or_else(|_| Arc::new(ActiveMicTelemetry::new()))
    }

    /// Fecha o medidor de microfone sob demanda se a UI parar de enviar heartbeats por > 2,5 s.
    pub fn expire_idle_mic_test(&self) {
        if let Ok(mut guard) = self.control.lock() {
            if let Some(last) = guard.mic_test_last_heartbeat {
                if last.elapsed() >= Duration::from_millis(2500) {
                    guard.mic_meter.stop();
                    guard.mic_test_last_heartbeat = None;
                }
            } else if guard.mic_meter.is_running() {
                guard.mic_meter.stop();
            }
        }
    }

    pub fn status_snapshot(&self) -> Result<DaemonStatusSnapshot, IpcError> {
        let (managed_bytes, ready_segments_count, latest_segment_id, active_plan_count) = {
            let store_guard = self
                .store
                .lock()
                .map_err(|_| IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"))?;
            let managed_bytes = store_guard
                .store
                .as_ref()
                .and_then(|s| s.total_managed_bytes().ok())
                .unwrap_or(0);
            let (ready_segments_count, latest_segment_id, _) = store_guard
                .store
                .as_ref()
                .and_then(|s| s.ready_segments_summary().ok())
                .unwrap_or((0, 0, None));
            let active_plan_count = store_guard.plans.active_plan_count();
            (
                managed_bytes,
                ready_segments_count,
                latest_segment_id,
                active_plan_count,
            )
        };

        let guard = self
            .control
            .lock()
            .map_err(|_| IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"))?;
        Ok(DaemonStatusSnapshot {
            protocol_version: PROTOCOL_VERSION,
            daemon_pid: self.daemon_pid,
            recording_active: guard.recording_active,
            ui_open_requests: guard.ui_open_requests,
            active_plan_count,
            allow_exit: self.allow_exit.load(Ordering::SeqCst),
            discord_rpc_compiled: cfg!(feature = "discord-rpc"),
            drive_compiled: cfg!(feature = "drive"),
            last_save_last_seconds: guard.last_save_last_seconds,
            wgc_yellow_border_mandatory: guard.wgc_yellow_border_mandatory,
            capture_diagnostic: guard.capture_diagnostic.clone(),
            process_loopback_reduced: guard.process_loopback_reduced,
            process_loopback_reason: guard.process_loopback_reason.clone(),
            managed_bytes,
            free_volume_bytes: guard.free_volume_bytes,
            active_game_name: guard.active_game_name.clone(),
            active_session_state: guard.active_session_state.clone(),
            foreground_exe: guard.foreground_exe.clone(),
            detection_status: guard.detection_status.clone(),
            pending_suggested_game: guard.pending_suggested_game.clone(),
            ready_segments_count,
            latest_segment_id,
            storage_generation: guard.storage_generation,
        })
    }

    pub(crate) fn recording_requested(&self) -> bool {
        self.control.lock().unwrap().recording_active
    }

    pub fn set_recording_active(&self, active: bool) {
        if let Ok(mut guard) = self.control.lock() {
            guard.recording_active = active;
        }
    }

    pub fn set_wgc_yellow_border_mandatory(&self, mandatory: bool) {
        if let Ok(mut guard) = self.control.lock() {
            guard.wgc_yellow_border_mandatory = mandatory;
        }
    }

    pub fn set_capture_diagnostic(&self, diagnostic: Option<String>) {
        if let Ok(mut guard) = self.control.lock() {
            guard.capture_diagnostic = diagnostic;
        }
    }

    pub fn capture_diagnostic(&self) -> Option<String> {
        self.control
            .lock()
            .ok()
            .and_then(|g| g.capture_diagnostic.clone())
    }

    pub fn set_process_loopback_status(&self, reduced: bool, reason: Option<String>) {
        if let Ok(mut guard) = self.control.lock() {
            guard.process_loopback_reduced = reduced;
            guard.process_loopback_reason = reason;
        }
    }

    pub fn set_free_volume_bytes(&self, bytes: u64) {
        if let Ok(mut guard) = self.control.lock() {
            guard.free_volume_bytes = bytes;
        }
    }

    pub fn set_active_session_info(&self, game_name: Option<String>, state: Option<String>) {
        if let Ok(mut guard) = self.control.lock() {
            guard.active_game_name = game_name;
            guard.active_session_state = state;
        }
    }

    pub fn set_detection_feedback(
        &self,
        foreground_exe: Option<String>,
        detection_status: Option<String>,
    ) {
        if let Ok(mut guard) = self.control.lock() {
            guard.foreground_exe = foreground_exe;
            guard.detection_status = detection_status;
        }
    }

    pub fn set_pending_suggested_game(&self, suggestion: Option<SuggestedGameInfo>) {
        if let Ok(mut guard) = self.control.lock() {
            guard.pending_suggested_game = suggestion;
        }
    }

    pub fn set_app_config(&self, config: AppConfig) {
        if let Ok(mut guard) = self.control.lock() {
            guard.config = config;
        }
    }

    pub fn current_config(&self) -> AppConfig {
        self.control
            .lock()
            .map(|g| g.config.clone())
            .unwrap_or_default()
    }

    pub fn set_shortcuts(&self, shortcuts: Vec<ShortcutBinding>) {
        if let Ok(mut guard) = self.control.lock() {
            guard.shortcuts = shortcuts;
        }
    }

    pub fn toggle_recording_local(&self) -> bool {
        if let Ok(mut guard) = self.control.lock() {
            guard.recording_active = !guard.recording_active;
            guard.recording_active
        } else {
            false
        }
    }

    pub fn configure_runtime_storage(
        &self,
        config_file: PathBuf,
        home_dir: PathBuf,
        db_path: PathBuf,
        fixed_db_path: Option<PathBuf>,
        bind_pid: bool,
    ) {
        let mut g = self.control.lock().unwrap();
        g.config_file = Some(config_file);
        g.home_dir = Some(home_dir);
        g.db_path = Some(db_path);
        g.fixed_db_path = fixed_db_path;
        g.ui_pid = bind_pid.then_some(0);
    }

    pub fn storage_binding(&self) -> Option<(u64, PathBuf, ManagedBufferRoot)> {
        let g = self.control.lock().ok()?;
        let db = g.db_path.clone()?;
        let root = g.managed_root.clone()?;
        Some((g.storage_generation, db, root))
    }

    #[allow(dead_code)]
    pub(crate) fn enable_runtime(&self, path: PathBuf, bind_pid: bool) {
        let mut g = self.control.lock().unwrap();
        g.config_file = Some(path);
        g.ui_pid = bind_pid.then_some(0);
    }

    pub(crate) fn bind_ui(&self, pid: u32) {
        self.control.lock().unwrap().ui_pid = Some(pid);
    }

    pub(crate) fn controls(&self, revision: u64) -> (bool, Option<AppConfig>, Vec<(u32, i64)>) {
        let mut g = self.control.lock().unwrap();
        (
            g.recording_active,
            (g.config.revision != revision).then(|| g.config.clone()),
            g.pending_saves.drain(..).collect(),
        )
    }

    #[allow(dead_code)]
    pub(crate) fn take_pending_game_confirmations(&self) -> Vec<(String, String)> {
        self.control
            .lock()
            .map(|mut g| g.pending_game_confirmations.drain(..).collect())
            .unwrap_or_default()
    }

    // Reserva sob o mutex `control` (mesmo de CancelExport), consultando SQLite sob `store` sem aninhar locks.
    pub(crate) fn claim_export(&self) -> Result<Option<(i64, Arc<AtomicBool>)>, StoreError> {
        if self.control.lock().unwrap().running.is_some() {
            return Ok(None);
        }
        let next_id = {
            let sg = self.store.lock().unwrap();
            match sg.store.as_ref() {
                Some(idx) => idx.next_queued()?,
                None => None,
            }
        };
        if let Some(id) = next_id {
            let mut cg = self.control.lock().unwrap();
            if cg.running.is_none() {
                let flag = Arc::new(AtomicBool::new(false));
                cg.running = Some((id, flag.clone()));
                return Ok(Some((id, flag)));
            }
        }
        Ok(None)
    }
    pub(crate) fn finish_export(&self) {
        self.control.lock().unwrap().running = None;
    }
    pub(crate) fn stop_export(&self) {
        if let Some((_, flag)) = &self.control.lock().unwrap().running {
            flag.store(true, Ordering::Release);
        }
    }

    pub fn record_save_last_local(&self, seconds: u32) {
        if let Ok(mut guard) = self.control.lock() {
            guard.last_save_last_seconds = Some(seconds);
            let qpc = guard.clock.now_qpc();
            if guard.pending_saves.len() < 32 {
                guard.pending_saves.push_back((seconds, qpc));
            }
        }
    }

    pub(crate) fn confirm_ui_visible(&self, count: u64) {
        if let Ok(mut g) = self.control.lock() {
            g.ui_visible_through = count;
        }
    }
    pub(crate) fn request_ui(&self) -> Result<u64, IpcError> {
        let mut guard = self
            .control
            .lock()
            .map_err(|_| IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"))?;
        guard.ui_open_requests = guard.ui_open_requests.saturating_add(1);
        Ok(guard.ui_open_requests)
    }

    pub fn ui_open_requests(&self) -> u64 {
        self.control.lock().map(|g| g.ui_open_requests).unwrap_or(0)
    }

    /// Chamado quando um cliente autenticado desconecta abruptamente do Named Pipe:
    /// executa `DELETE` em todos os planos `planning` não confirmados (Revisão 2.1).
    pub fn on_client_disconnected(&self, was_authenticated: bool) -> usize {
        if !was_authenticated {
            return 0;
        }
        if let Ok(mut cg) = self.control.lock() {
            cg.mic_meter.stop();
            cg.mic_test_last_heartbeat = None;
        }
        let Ok(mut sg) = self.store.lock() else {
            return 0;
        };
        let StoreState { store, plans } = &mut *sg;
        let Some(index) = store.as_mut() else {
            return 0;
        };
        plans.on_ui_disconnected(index).unwrap_or(0)
    }

    pub fn handle_envelope(
        &self,
        envelope: IpcEnvelope,
        session: &mut IpcSessionState,
    ) -> IpcResponse {
        let started_at = Instant::now();
        let cmd_label = ipc_command_label(&envelope.command);
        let response = self.handle_envelope_inner(envelope, session);
        let elapsed_ms = started_at.elapsed().as_millis();
        if elapsed_ms >= 250 {
            crate::logging::log(format!(
                "IPC lento: {cmd_label} levou {elapsed_ms} ms (client_pid={})",
                session.client_pid
            ));
        }
        response
    }

    fn handle_envelope_inner(
        &self,
        envelope: IpcEnvelope,
        session: &mut IpcSessionState,
    ) -> IpcResponse {
        let id = envelope.id;

        if let IpcCommand::Hello {
            protocol_version,
            auth_token,
        } = envelope.command
        {
            if protocol_version != PROTOCOL_VERSION {
                return IpcResponse::err(
                    id,
                    IpcError::new(
                        IpcErrorCode::ProtocolMismatch,
                        format!(
                            "versão de protocolo incompatível (cliente={protocol_version}, daemon={PROTOCOL_VERSION})"
                        ),
                    ),
                );
            }
            let (launcher, wrong_pid) = match self.control.lock() {
                Ok(g) => (
                    auth_token.is_empty() && g.config_file.is_some(),
                    g.ui_pid
                        .is_some_and(|pid| pid == 0 || pid != session.client_pid),
                ),
                Err(_) => (false, true),
            };
            if !launcher
                && (wrong_pid
                    || !constant_time_eq(auth_token.as_bytes(), self.auth_token.as_bytes()))
            {
                return IpcResponse::err(
                    id,
                    IpcError::new(
                        IpcErrorCode::Unauthorized,
                        "token de autenticação IPC inválido",
                    ),
                );
            }
            session.launcher = launcher;
            session.authenticated = !launcher;
            return IpcResponse::ok(
                id,
                IpcResponsePayload::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    daemon_pid: self.daemon_pid,
                    client_pid: session.client_pid,
                },
            );
        }

        if !session.authenticated
            && !(session.launcher
                && matches!(
                    envelope.command,
                    IpcCommand::OpenUi { .. } | IpcCommand::UiWindowStatus { .. }
                ))
        {
            return IpcResponse::err(
                id,
                IpcError::new(
                    IpcErrorCode::Unauthorized,
                    "handshake Hello obrigatório antes de enviar comandos IPC",
                ),
            );
        }

        match envelope.command {
            IpcCommand::Hello { .. } => unreachable!(),
            IpcCommand::Ping => IpcResponse::ok(
                id,
                IpcResponsePayload::Pong {
                    protocol_version: PROTOCOL_VERSION,
                },
            ),
            IpcCommand::GetStatus => match self.status_snapshot() {
                Ok(snapshot) => IpcResponse::ok(id, IpcResponsePayload::Status(snapshot)),
                Err(err) => IpcResponse::err(id, err),
            },
            IpcCommand::UiWindowStatus { request_count } => {
                let visible = self
                    .control
                    .lock()
                    .is_ok_and(|g| request_count > 0 && g.ui_visible_through >= request_count);
                IpcResponse::ok(id, IpcResponsePayload::UiWindowStatus { visible })
            }
            IpcCommand::OpenUi { foreground_allowed } => {
                // Um iniciador externo pode abrir a janela mesmo sem a concessão de foco.
                // O Windows decide se ela recebe o foco ou só pisca na barra.
                if !foreground_allowed && !session.launcher {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::ForegroundHandoffRequired,
                            "OpenUi exige AllowSetForegroundWindow(daemon_pid) prévio",
                        ),
                    );
                }
                match self.request_ui() {
                    Ok(request_count) => IpcResponse::ok(
                        id,
                        IpcResponsePayload::UiOpenAccepted {
                            daemon_pid: self.daemon_pid,
                            request_count,
                        },
                    ),
                    Err(err) => IpcResponse::err(id, err),
                }
            }
            IpcCommand::ToggleRecording => match self.control.lock() {
                Ok(mut guard) => {
                    guard.recording_active = !guard.recording_active;
                    IpcResponse::ok(
                        id,
                        IpcResponsePayload::RecordingToggled {
                            recording_active: guard.recording_active,
                        },
                    )
                }
                Err(_) => IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                ),
            },
            IpcCommand::SaveLast { seconds, upload } => {
                if upload {
                    return IpcResponse::err(
                        id,
                        IpcError::unsupported(
                            "drive",
                            "upload em SaveLast indisponível sem a feature `drive`",
                        ),
                    );
                }
                if seconds == 0 {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::InvalidRequest,
                            "duração de SaveLast deve ser > 0 segundos",
                        ),
                    );
                }
                match self.control.lock() {
                    Ok(mut guard) => {
                        guard.last_save_last_seconds = Some(seconds);
                        let qpc = guard.clock.now_qpc();
                        if guard.pending_saves.len() < 32 {
                            guard.pending_saves.push_back((seconds, qpc));
                        }
                        IpcResponse::ok(
                            id,
                            IpcResponsePayload::SaveLastAccepted { seconds, upload },
                        )
                    }
                    Err(_) => IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                    ),
                }
            }
            IpcCommand::QueryTimeline {
                from_utc_ms,
                to_utc_ms,
                cursor,
                limit,
            } => self.handle_query_timeline(id, from_utc_ms, to_utc_ms, cursor, limit),
            IpcCommand::ListThumbnails {
                session_id,
                from_ms,
                to_ms,
                cursor,
                limit,
            } => self.handle_list_thumbnails(id, session_id, from_ms, to_ms, cursor, limit),
            IpcCommand::PreviewBatch { thumbnail_ids } => {
                self.handle_preview_batch(id, thumbnail_ids)
            }
            IpcCommand::GetSessionMediaLayout { session_id } => {
                self.handle_get_session_media_layout(id, session_id)
            }
            IpcCommand::ListExports { limit } => self.handle_list_exports(id, limit),
            IpcCommand::GetConfig => self.handle_get_config(id),
            IpcCommand::SetConfig {
                expected_revision,
                patch,
            } => self.handle_set_config(id, expected_revision, patch),
            IpcCommand::ResolveSuggestedGame {
                exe_key,
                display_name,
                action,
            } => self.handle_resolve_suggested_game(id, exe_key, display_name, action),
            IpcCommand::CreateExportPlan {
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                segment_ids,
                ttl_ms,
            } => self.handle_create_export_plan(
                id,
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                segment_ids,
                ttl_ms.unwrap_or(DEFAULT_PLAN_TTL_MS),
            ),
            IpcCommand::ConfirmExportPlan {
                plan_id,
                request_key,
                upload,
            } => {
                if upload {
                    return IpcResponse::err(
                        id,
                        IpcError::unsupported(
                            "drive",
                            "upload em ConfirmExportPlan indisponível sem a feature `drive`",
                        ),
                    );
                }
                let mut guard = match self.store.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        return IpcResponse::err(
                            id,
                            IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                        )
                    }
                };
                let StoreState { store, plans } = &mut *guard;
                let Some(index) = store.as_mut() else {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
                    );
                };
                match plans.confirm_plan(index, &plan_id, &request_key) {
                    Ok(export_id) => IpcResponse::ok(
                        id,
                        IpcResponsePayload::ExportPlanConfirmed { export_id, upload },
                    ),
                    Err(err) => IpcResponse::err(id, map_store_error(err)),
                }
            }
            IpcCommand::PlanExport {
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
                id,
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
            IpcCommand::CancelExport { export_id } => self.handle_cancel_export(id, export_id),
            IpcCommand::StartSaveLast {
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                request_key,
                upload,
            } => self.handle_start_save_last(
                id,
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                request_key,
                upload,
            ),
            IpcCommand::ExecuteExport {
                export_id,
                strategy,
            } => self.handle_execute_export(id, export_id, strategy),
            IpcCommand::ReleasePlan { export_id } => {
                let mut guard = match self.store.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        return IpcResponse::err(
                            id,
                            IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                        )
                    }
                };
                let StoreState { store, plans } = &mut *guard;
                let Some(index) = store.as_mut() else {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
                    );
                };
                match plans.cancel_plan(index, export_id) {
                    Ok(deleted) => {
                        IpcResponse::ok(id, IpcResponsePayload::PlanReleased { export_id, deleted })
                    }
                    Err(err) => IpcResponse::err(id, map_store_error(err)),
                }
            }
            IpcCommand::ReleaseAllUnconfirmedPlans => {
                let mut guard = match self.store.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        return IpcResponse::err(
                            id,
                            IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                        )
                    }
                };
                let StoreState { store, plans } = &mut *guard;
                let Some(index) = store.as_mut() else {
                    return IpcResponse::ok(
                        id,
                        IpcResponsePayload::AllUnconfirmedPlansReleased { deleted_count: 0 },
                    );
                };
                match plans.on_ui_disconnected(index) {
                    Ok(deleted_count) => IpcResponse::ok(
                        id,
                        IpcResponsePayload::AllUnconfirmedPlansReleased { deleted_count },
                    ),
                    Err(err) => IpcResponse::err(id, map_store_error(err)),
                }
            }
            IpcCommand::ShutdownDaemon { allow_exit } => {
                if !allow_exit {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::InvalidState,
                            "encerramento do daemon recusado porque allow_exit=false",
                        ),
                    );
                }
                self.allow_exit.store(true, Ordering::SeqCst);
                IpcResponse::ok(id, IpcResponsePayload::ShutdownAccepted)
            }
            IpcCommand::Voice { action } => self.handle_voice(id, action),
            IpcCommand::Connect { service } => self.handle_service_toggle(id, service, true),
            IpcCommand::Disconnect { service } => self.handle_service_toggle(id, service, false),
            IpcCommand::RetryUpload { export_id } => self.handle_retry_upload(id, export_id),
            IpcCommand::MicTestHeartbeat { active } => self.handle_mic_test_heartbeat(id, active),
        }
    }

    fn handle_mic_test_heartbeat(&self, id: u64, active: bool) -> IpcResponse {
        let mut guard = match self.control.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                )
            }
        };

        if !active {
            guard.mic_meter.stop();
            guard.mic_test_last_heartbeat = None;
            return IpcResponse::ok(
                id,
                IpcResponsePayload::MicTestLevel {
                    active: false,
                    peak_linear: 0.0,
                    device_name: None,
                    error: None,
                    using_active_recording: false,
                },
            );
        }

        guard.mic_test_last_heartbeat = Some(Instant::now());

        if let Some((peak_linear, device_name)) = guard.active_mic_telemetry.read_snapshot() {
            if guard.mic_meter.is_running() {
                guard.mic_meter.stop();
            }
            return IpcResponse::ok(
                id,
                IpcResponsePayload::MicTestLevel {
                    active: true,
                    peak_linear,
                    device_name,
                    error: None,
                    using_active_recording: true,
                },
            );
        }

        guard.mic_meter.ensure_started();
        let sample = guard.mic_meter.sample();
        IpcResponse::ok(
            id,
            IpcResponsePayload::MicTestLevel {
                active: true,
                peak_linear: sample.peak_linear,
                device_name: sample.device_name,
                error: sample.error,
                using_active_recording: false,
            },
        )
    }

    fn handle_query_timeline(
        &self,
        id: u64,
        from_utc_ms: i64,
        to_utc_ms: i64,
        cursor: Option<TimelineCursor>,
        limit: u32,
    ) -> IpcResponse {
        if to_utc_ms <= from_utc_ms {
            return IpcResponse::err(
                id,
                IpcError::new(
                    IpcErrorCode::InvalidRequest,
                    "janela UTC inválida em QueryTimeline (to_utc_ms <= from_utc_ms)",
                ),
            );
        }
        let guard = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                )
            }
        };
        let Some(index) = guard.store.as_ref() else {
            return IpcResponse::ok(
                id,
                IpcResponsePayload::TimelinePage {
                    items: Vec::new(),
                    next_cursor: None,
                    has_more: false,
                },
            );
        };
        let eff_limit = if limit == 0 { 200 } else { limit as usize };
        match index.query_timeline_page(from_utc_ms, to_utc_ms, cursor, eff_limit) {
            Ok(page) => {
                if cursor.is_none() && page.items.is_empty() {
                    if let Ok((ready_count, _, bounds)) = index.ready_segments_summary() {
                        if ready_count > 0 {
                            crate::logging::log(format!(
                                "Timeline: janela UTC [{from_utc_ms}, {to_utc_ms}) retornou 0 segmentos, mas existem {ready_count} prontos no SQLite (intervalo={bounds:?})"
                            ));
                        }
                    }
                }
                IpcResponse::ok(
                    id,
                    IpcResponsePayload::TimelinePage {
                        items: page.items,
                        next_cursor: page.next_cursor,
                        has_more: page.has_more,
                    },
                )
            }
            Err(err) => IpcResponse::err(id, map_store_error(err)),
        }
    }

    fn handle_list_thumbnails(
        &self,
        id: u64,
        session_id: i64,
        from_ms: u64,
        to_ms: u64,
        cursor: Option<ThumbnailCursor>,
        limit: u32,
    ) -> IpcResponse {
        if to_ms <= from_ms {
            return IpcResponse::err(
                id,
                IpcError::new(
                    IpcErrorCode::InvalidRequest,
                    "intervalo inválido em ListThumbnails (to_ms <= from_ms)",
                ),
            );
        }
        let guard = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                )
            }
        };
        let Some(index) = guard.store.as_ref() else {
            return IpcResponse::ok(
                id,
                IpcResponsePayload::ThumbnailsPage {
                    items: Vec::new(),
                    next_cursor: None,
                    has_more: false,
                },
            );
        };
        let eff_limit = if limit == 0 { 128 } else { limit as usize };
        match index.list_thumbnails_in_range(session_id, from_ms, to_ms, cursor, eff_limit) {
            Ok((rows, next_cursor, has_more)) => {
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
                IpcResponse::ok(
                    id,
                    IpcResponsePayload::ThumbnailsPage {
                        items,
                        next_cursor,
                        has_more,
                    },
                )
            }
            Err(err) => IpcResponse::err(id, map_store_error(err)),
        }
    }

    fn handle_get_session_media_layout(&self, id: u64, session_id: i64) -> IpcResponse {
        let root = match self.control.lock() {
            Ok(g) => match g.managed_root.clone() {
                Some(r) => r,
                None => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::InvalidState,
                            "ManagedBufferRoot indisponível no roteador IPC",
                        ),
                    )
                }
            },
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                )
            }
        };

        // Fase 1 (lock curto apenas no SQLite): lê metadados da sessão e segmentos `ready`.
        let (session, mut ready_segments) = {
            let guard = match self.store.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                    )
                }
            };
            let Some(index) = guard.store.as_ref() else {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
                );
            };
            let session = match index.get_session(session_id) {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::NotFound,
                            format!("sessão {session_id} não encontrada"),
                        ),
                    )
                }
                Err(err) => return IpcResponse::err(id, map_store_error(err)),
            };
            let ready_segments = match index.list_ready_segments_for_session(session_id) {
                Ok(s) => s,
                Err(err) => return IpcResponse::err(id, map_store_error(err)),
            };
            (session, ready_segments)
        };

        // Fase 2 (100% fora de qualquer mutex): canonicalização de caminhos no sistema de arquivos.
        let init_abs = match root.resolve_safe_rel_path(&session.init_path) {
            Ok(p) => p.to_string_lossy().into_owned(),
            Err(err) => return IpcResponse::err(id, map_store_error(err)),
        };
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

        IpcResponse::ok(
            id,
            IpcResponsePayload::SessionMediaLayout {
                session_id,
                init_abs_path: init_abs,
                width: session.width,
                height: session.height,
                segments,
            },
        )
    }

    fn handle_preview_batch(&self, id: u64, thumbnail_ids: Vec<i64>) -> IpcResponse {
        let managed_root = match self.control.lock() {
            Ok(g) => g.managed_root.clone(),
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                )
            }
        };

        // Fase 1 (lock curto apenas no SQLite): resolve metadados em lote e solta o mutex antes da E/S.
        let records = {
            let guard = match self.store.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                    )
                }
            };
            let Some(index) = guard.store.as_ref() else {
                let items = thumbnail_ids
                    .into_iter()
                    .map(|thumbnail_id| PreviewBatchItem::Gone { thumbnail_id })
                    .collect();
                return IpcResponse::ok(
                    id,
                    IpcResponsePayload::PreviewBatch {
                        items,
                        truncated: false,
                    },
                );
            };
            let mut out = Vec::with_capacity(thumbnail_ids.len());
            for thumb_id in thumbnail_ids {
                let rec = index.get_thumbnail_for_preview(thumb_id).ok().flatten();
                out.push((thumb_id, rec));
            }
            out
        };

        // Fase 2 (100% fora de qualquer mutex): leitura JPEG do disco e codificação Base64.
        let mut items = Vec::with_capacity(records.len());
        let mut accumulated_b64_bytes = 0usize;
        let mut truncated = false;

        for (thumb_id, record_opt) in records {
            let Some((thumb, session_root_path)) = record_opt else {
                items.push(PreviewBatchItem::Gone {
                    thumbnail_id: thumb_id,
                });
                continue;
            };

            let resolved_root = match managed_root.as_ref() {
                Some(r) if r.dir_string() == session_root_path => Some(r.clone()),
                _ => ManagedBufferRoot::open_existing(Path::new(&session_root_path)).ok(),
            };
            let Some(root) = resolved_root else {
                items.push(PreviewBatchItem::Gone {
                    thumbnail_id: thumb_id,
                });
                continue;
            };
            let Ok(abs_path) = root.resolve_safe_rel_path(&thumb.rel_path) else {
                items.push(PreviewBatchItem::Gone {
                    thumbnail_id: thumb_id,
                });
                continue;
            };

            // O daemon é o único leitor de JPEG: copia bytes para RAM e fecha o handle antes de responder.
            let Ok(raw_bytes) = std::fs::read(&abs_path) else {
                items.push(PreviewBatchItem::Gone {
                    thumbnail_id: thumb_id,
                });
                continue;
            };

            let jpeg_base64 = base64::engine::general_purpose::STANDARD.encode(&raw_bytes);
            if !items.is_empty()
                && accumulated_b64_bytes.saturating_add(jpeg_base64.len())
                    > MAX_PREVIEW_BATCH_BASE64_BYTES
            {
                truncated = true;
                break;
            }
            accumulated_b64_bytes = accumulated_b64_bytes.saturating_add(jpeg_base64.len());
            items.push(PreviewBatchItem::Ready {
                thumbnail_id: thumb.thumbnail_id,
                width: thumb.width,
                height: thumb.height,
                jpeg_base64,
            });
        }

        IpcResponse::ok(id, IpcResponsePayload::PreviewBatch { items, truncated })
    }

    fn handle_list_exports(&self, id: u64, limit: u32) -> IpcResponse {
        let guard = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                )
            }
        };
        let Some(index) = guard.store.as_ref() else {
            return IpcResponse::ok(id, IpcResponsePayload::ExportsList { items: Vec::new() });
        };
        let eff_limit = if limit == 0 { 50 } else { limit as usize };
        match index.list_recent_exports(eff_limit) {
            Ok(items) => IpcResponse::ok(id, IpcResponsePayload::ExportsList { items }),
            Err(err) => IpcResponse::err(id, map_store_error(err)),
        }
    }

    fn handle_get_config(&self, id: u64) -> IpcResponse {
        let (managed_bytes, games) = {
            let store_guard = match self.store.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                    )
                }
            };
            let managed_bytes = store_guard
                .store
                .as_ref()
                .and_then(|s| s.total_managed_bytes().ok())
                .unwrap_or(0);
            let games = store_guard
                .store
                .as_ref()
                .and_then(|s| s.list_games().ok())
                .unwrap_or_default();
            (managed_bytes, games)
        };
        let guard = match self.control.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                )
            }
        };
        IpcResponse::ok(
            id,
            IpcResponsePayload::Config {
                config: guard.config.clone(),
                shortcuts: guard.shortcuts.clone(),
                games,
                managed_bytes,
                free_volume_bytes: guard.free_volume_bytes,
            },
        )
    }

    fn handle_set_config(
        &self,
        id: u64,
        expected_revision: u64,
        patch: ConfigPatch,
    ) -> IpcResponse {
        // Fase 1 (lock curto em `control`): valida patch e coleta metadados de armazenamento.
        let (
            prev_buffer_root,
            prev_export_root,
            next,
            config_file,
            home_dir,
            fixed_db_path,
            existing_uuid,
        ) = {
            let guard = match self.control.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                    )
                }
            };
            let prev_buffer_root = guard.config.buffer_root.clone();
            let prev_export_root = guard.config.export_root.clone();
            crate::logging::log(format!(
                "SetConfig recebido: expected_rev={} atual_rev={}",
                expected_revision, guard.config.revision
            ));

            let mut next = guard.config.clone();
            if let Err(err) = next.apply_patch(expected_revision, patch) {
                crate::logging::log(format!("SetConfig recusado na validação: {err}"));
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::InvalidRequest, err.to_string()),
                );
            }
            let existing_uuid = guard
                .managed_root
                .as_ref()
                .map(|r| r.marker().buffer_uuid.clone());
            (
                prev_buffer_root,
                prev_export_root,
                next,
                guard.config_file.clone(),
                guard.home_dir.clone(),
                guard.fixed_db_path.clone(),
                existing_uuid,
            )
        };

        let buffer_root_changed = next.buffer_root != prev_buffer_root;
        let export_root_changed = next.export_root != prev_export_root;

        // Fase 2 (100% fora de qualquer mutex): criação de pastas, abertura de novo SQLite e gravação atômica.
        let mut pending_storage_swap: Option<(ManagedBufferRoot, PathBuf, StoreIndex, Option<u64>)> =
            None;
        if let Some(config_path) = config_file {
            if let Err(err) = std::fs::create_dir_all(&next.export_root) {
                let msg = format!(
                    "Não foi possível preparar a pasta de exports ({}): {err}",
                    next.export_root.display()
                );
                crate::logging::log(format!("SetConfig falhou: {msg}"));
                return IpcResponse::err(id, IpcError::new(IpcErrorCode::InvalidRequest, msg));
            }

            if buffer_root_changed {
                if let Err(err) = std::fs::create_dir_all(&next.buffer_root) {
                    let msg = format!(
                        "Não foi possível criar/acessar a pasta do buffer ({}): {err}",
                        next.buffer_root.display()
                    );
                    crate::logging::log(format!("SetConfig falhou: {msg}"));
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::InvalidRequest, msg),
                    );
                }

                let resolved_uuid = existing_uuid.or_else(|| {
                    home_dir.as_ref().and_then(|home| {
                        std::fs::read_to_string(home.join("buffer-id"))
                            .ok()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                    })
                });

                let new_root = match ManagedBufferRoot::initialize(
                    &next.buffer_root,
                    resolved_uuid.as_deref(),
                ) {
                    Ok(root) => root,
                    Err(err) => {
                        let msg = format!(
                            "Falha ao inicializar buffer em {}: {err}",
                            next.buffer_root.display()
                        );
                        crate::logging::log(format!("SetConfig falhou: {msg}"));
                        return IpcResponse::err(
                            id,
                            IpcError::new(IpcErrorCode::InvalidRequest, msg),
                        );
                    }
                };

                if let Some(home) = &home_dir {
                    let pointer = home.join("buffer-id");
                    if !pointer.exists() {
                        let _ = std::fs::write(&pointer, &new_root.marker().buffer_uuid);
                    }
                }

                let new_db = fixed_db_path
                    .unwrap_or_else(|| new_root.dir().join("index.sqlite"));
                let new_store = match StoreIndex::open(&new_db) {
                    Ok(store) => store,
                    Err(err) => {
                        let msg = format!(
                            "Falha ao abrir índice SQLite no novo buffer ({}): {err}",
                            new_db.display()
                        );
                        crate::logging::log(format!("SetConfig falhou: {msg}"));
                        return IpcResponse::err(
                            id,
                            IpcError::new(IpcErrorCode::Internal, msg),
                        );
                    }
                };
                let free_bytes = OsVolumeSpaceProvider.query_free_bytes(new_root.dir()).ok();
                pending_storage_swap = Some((new_root, new_db, new_store, free_bytes));
            }

            if let Err(err) = next.save_atomic(&config_path) {
                let msg = format!(
                    "Falha ao gravar configuração em {}: {err}",
                    config_path.display()
                );
                crate::logging::log(format!("SetConfig falhou: {msg}"));
                return IpcResponse::err(id, IpcError::new(IpcErrorCode::Internal, msg));
            }
        }

        // Fase 3: alterna `store` (se houve troca de buffer) e depois atualiza `control`.
        if let Some((new_root, new_db, new_store, free_bytes)) = pending_storage_swap {
            if let Ok(mut sg) = self.store.lock() {
                let StoreState { store, plans } = &mut *sg;
                if let Some(old_store) = store.as_mut() {
                    let _ = plans.on_ui_disconnected(old_store);
                    let _ = old_store.checkpoint_passive();
                }
                *store = Some(new_store);
            }
            crate::logging::log(format!(
                "Buffer alternado com sucesso: {} -> {} (db={})",
                prev_buffer_root.display(),
                next.buffer_root.display(),
                new_db.display()
            ));
            if let Ok(mut cg) = self.control.lock() {
                if let Some(free) = free_bytes {
                    cg.free_volume_bytes = free;
                }
                cg.managed_root = Some(new_root);
                cg.db_path = Some(new_db);
                cg.storage_generation = cg.storage_generation.saturating_add(1);
                cg.capture_diagnostic = None;
                cg.config = next.clone();
            }
        } else if let Ok(mut cg) = self.control.lock() {
            cg.config = next.clone();
        }

        crate::logging::log(format!(
            "Configuração salva rev={} buffer_root={} (alterado={}) export_root={} (alterado={}) allowlist={} blocklist={} strict_mode={} auto_record={}",
            next.revision,
            next.buffer_root.display(),
            buffer_root_changed,
            next.export_root.display(),
            export_root_changed,
            next.allowlist.len(),
            next.blocklist.len(),
            next.strict_mode,
            next.auto_record_on_start
        ));
        IpcResponse::ok(id, IpcResponsePayload::ConfigUpdated { config: next })
    }

    fn handle_resolve_suggested_game(
        &self,
        id: u64,
        exe_key: String,
        display_name: String,
        action: SuggestedGameAction,
    ) -> IpcResponse {
        let mut guard = match self.control.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                )
            }
        };
        let norm_key = normalize_exe_key(&exe_key);
        if norm_key.is_empty() {
            return IpcResponse::err(
                id,
                IpcError::new(IpcErrorCode::InvalidRequest, "executável sugerido inválido"),
            );
        }
        let clean_name = if display_name.trim().is_empty() {
            norm_key.clone()
        } else {
            display_name.trim().to_string()
        };

        match action {
            SuggestedGameAction::Ignore => {
                guard.pending_suggested_game = None;
                crate::logging::log(format!(
                    "Detecção: sugestão ignorada pelo usuário exe={norm_key}"
                ));
                return IpcResponse::ok(
                    id,
                    IpcResponsePayload::ConfigUpdated {
                        config: guard.config.clone(),
                    },
                );
            }
            SuggestedGameAction::AllowAndRecord => {
                let mut next = guard.config.clone();
                next.blocklist.retain(|e| normalize_exe_key(e) != norm_key);
                if !next.allowlist.iter().any(|e| normalize_exe_key(e) == norm_key) {
                    next.allowlist.push(norm_key.clone());
                }
                if !next
                    .known_catalog
                    .iter()
                    .any(|g| normalize_exe_key(&g.exe_key) == norm_key)
                {
                    next.known_catalog
                        .push(CatalogGameRule::new(&norm_key, clean_name.clone()));
                }
                next.normalize();
                if let Err(err) = next.validate() {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::InvalidRequest, err.to_string()),
                    );
                }
                next.revision = next.revision.saturating_add(1);
                if let Some(config_path) = &guard.config_file {
                    if let Err(err) = next.save_atomic(config_path) {
                        return IpcResponse::err(
                            id,
                            IpcError::new(
                                IpcErrorCode::Internal,
                                format!("Falha ao salvar autorização do jogo: {err}"),
                            ),
                        );
                    }
                }
                guard.config = next;
                guard.pending_suggested_game = None;
                guard
                    .pending_game_confirmations
                    .push_back((norm_key.clone(), clean_name.clone()));
                crate::logging::log(format!(
                    "Detecção: jogo autorizado pelo usuário exe={norm_key} ({clean_name}) rev={}",
                    guard.config.revision
                ));
            }
            SuggestedGameAction::Block => {
                let mut next = guard.config.clone();
                next.allowlist.retain(|e| normalize_exe_key(e) != norm_key);
                next.known_catalog
                    .retain(|g| normalize_exe_key(&g.exe_key) != norm_key);
                if !next.blocklist.iter().any(|e| normalize_exe_key(e) == norm_key) {
                    next.blocklist.push(norm_key.clone());
                }
                next.normalize();
                if let Err(err) = next.validate() {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::InvalidRequest, err.to_string()),
                    );
                }
                next.revision = next.revision.saturating_add(1);
                if let Some(config_path) = &guard.config_file {
                    if let Err(err) = next.save_atomic(config_path) {
                        return IpcResponse::err(
                            id,
                            IpcError::new(
                                IpcErrorCode::Internal,
                                format!("Falha ao salvar bloqueio do jogo: {err}"),
                            ),
                        );
                    }
                }
                guard.config = next;
                guard.pending_suggested_game = None;
                crate::logging::log(format!(
                    "Detecção: jogo bloqueado pelo usuário exe={norm_key} ({clean_name}) rev={}",
                    guard.config.revision
                ));
            }
        }

        IpcResponse::ok(
            id,
            IpcResponsePayload::ConfigUpdated {
                config: guard.config.clone(),
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_create_export_plan(
        &self,
        id: u64,
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        segment_ids: Vec<i64>,
        ttl_ms: u64,
    ) -> IpcResponse {
        let plan_id = match generate_uuid_v4() {
            Ok(v) => v,
            Err(err) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(
                        IpcErrorCode::Internal,
                        format!("falha ao gerar plan_id via BCryptGenRandom: {err}"),
                    ),
                )
            }
        };
        let request_key = match generate_request_key_hex() {
            Ok(v) => v,
            Err(err) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(
                        IpcErrorCode::Internal,
                        format!("falha ao gerar request_key via BCryptGenRandom: {err}"),
                    ),
                )
            }
        };

        let mut guard = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                )
            }
        };
        let StoreState { store, plans } = &mut *guard;
        let Some(index) = store.as_mut() else {
            return IpcResponse::err(
                id,
                IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
            );
        };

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

        match plans.create_plan(index, params, ttl_ms) {
            Ok(ExportRecord { export_id, .. }) => IpcResponse::ok(
                id,
                IpcResponsePayload::ExportPlanCreated {
                    export_id,
                    plan_id,
                    request_key,
                },
            ),
            Err(err) => IpcResponse::err(id, map_store_error(err)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_plan_export(
        &self,
        id: u64,
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        strategy: MultiRunStrategy,
        explicit_request_key: Option<String>,
        ttl_ms: u64,
    ) -> IpcResponse {
        let plan_id = match generate_uuid_v4() {
            Ok(v) => v,
            Err(err) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(
                        IpcErrorCode::Internal,
                        format!("falha ao gerar plan_id via BCryptGenRandom: {err}"),
                    ),
                )
            }
        };
        let request_key = match explicit_request_key {
            Some(k) if !k.trim().is_empty() => k,
            _ => match generate_request_key_hex() {
                Ok(v) => v,
                Err(err) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::Internal,
                            format!("falha ao gerar request_key via BCryptGenRandom: {err}"),
                        ),
                    )
                }
            },
        };

        let root = match self.control.lock() {
            Ok(g) => match g.managed_root.clone() {
                Some(r) => r,
                None => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::InvalidState,
                            "ManagedBufferRoot indisponível no roteador IPC",
                        ),
                    )
                }
            },
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                )
            }
        };

        // Fase 1 (lock curto apenas no SQLite): purga expirados e lê metadados de sessão/segmentos.
        let (session, ready_segments) = {
            let mut guard = match self.store.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                    )
                }
            };
            let StoreState { store, plans } = &mut *guard;
            let Some(index) = store.as_mut() else {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
                );
            };
            // Purga planos expirados no relógio monotônico antes de planejar (evita colisão em UNIQUE(local_path)).
            let _ = plans.purge_expired_plans(index);

            let session = match index.get_session(session_id) {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::NotFound,
                            format!("sessão {session_id} não encontrada"),
                        ),
                    )
                }
                Err(err) => return IpcResponse::err(id, map_store_error(err)),
            };
            let ready_segments = match index.list_ready_segments_for_session(session_id) {
                Ok(s) => s,
                Err(err) => return IpcResponse::err(id, map_store_error(err)),
            };
            (session, ready_segments)
        };

        // Fase 2 (100% fora de qualquer mutex): pré-filtra segmentos candidatos (com margem >= 20 s
        // de pré-roll para busca do IDR anterior), resolve caminhos e executa `plan_remux_selection`.
        // Assim o loop de captura (3 ms) e o Named Pipe NUNCA bloqueiam em leitura de `.m4s`.
        let init_abs = match root.resolve_safe_rel_path(&session.init_path) {
            Ok(p) => p,
            Err(err) => return IpcResponse::err(id, map_store_error(err)),
        };
        let candidate_segments =
            filter_candidate_segments_for_plan(&ready_segments, in_ms, out_ms);
        let sources = match segments_to_remux_sources(&root, &candidate_segments) {
            Ok(s) => s,
            Err(err) => return IpcResponse::err(id, map_store_error(err)),
        };

        let prepared =
            match plan_remux_selection(&init_abs, &sources, in_ms, out_ms, mode, strategy) {
                Ok(p) => p,
                Err(err) => return IpcResponse::err(id, map_remux_error(err)),
            };

        // Fase 3 (lock curto apenas no SQLite): persiste a linha `planning` e seus pins.
        let mut guard = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                )
            }
        };
        let StoreState { store, plans } = &mut *guard;
        let Some(index) = store.as_mut() else {
            return IpcResponse::err(
                id,
                IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
            );
        };

        // Idempotência por `request_key` quando um plano idêntico já existe.
        if let Ok(Some(existing)) = index.find_export_by_request_key(&request_key) {
            let pinned = index
                .get_export_pinned_segment_ids(existing.export_id)
                .unwrap_or_default();
            return IpcResponse::ok(
                id,
                IpcResponsePayload::ExportPlanned {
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
                },
            );
        }

        // O identificador opaco conserva a escolha mesmo após recuperação da fila.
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

        match plans.create_plan(index, params, ttl_ms) {
            Ok(ExportRecord { export_id, .. }) => IpcResponse::ok(
                id,
                IpcResponsePayload::ExportPlanned {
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
                },
            ),
            Err(err) => IpcResponse::err(id, map_store_error(err)),
        }
    }

    fn handle_cancel_export(&self, id: u64, export_id: i64) -> IpcResponse {
        let (managed_root, now_utc_ms) = {
            let guard = match self.control.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                    )
                }
            };
            if let Some((id_running, flag)) = &guard.running {
                if *id_running == export_id {
                    flag.store(true, Ordering::Release);
                    return IpcResponse::ok(
                        id,
                        IpcResponsePayload::ExportCancelled {
                            export_id,
                            deleted_planning_row: false,
                            tail_snapshot_removed: false,
                        },
                    );
                }
            }
            (guard.managed_root.clone(), guard.clock.now_utc_ms())
        };

        let mut guard = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                )
            }
        };
        let StoreState { store, plans } = &mut *guard;
        let Some(index) = store.as_mut() else {
            return IpcResponse::err(
                id,
                IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
            );
        };

        match cancel_export_job(index, plans, managed_root.as_ref(), export_id, now_utc_ms) {
            Ok((deleted_planning_row, tail_snapshot_removed)) => IpcResponse::ok(
                id,
                IpcResponsePayload::ExportCancelled {
                    export_id,
                    deleted_planning_row,
                    tail_snapshot_removed,
                },
            ),
            Err(err) => IpcResponse::err(id, map_store_error(err)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_start_save_last(
        &self,
        id: u64,
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
        mode: ExportMode,
        local_path: String,
        explicit_request_key: Option<String>,
        upload: bool,
    ) -> IpcResponse {
        if upload {
            return IpcResponse::err(
                id,
                IpcError::unsupported(
                    "drive",
                    "upload em StartSaveLast indisponível sem a feature `drive`",
                ),
            );
        }
        if out_ms <= in_ms {
            return IpcResponse::err(
                id,
                IpcError::new(
                    IpcErrorCode::InvalidRequest,
                    "intervalo de StartSaveLast inválido (out_ms <= in_ms)",
                ),
            );
        }
        let request_key = match explicit_request_key {
            Some(k) if !k.trim().is_empty() => k,
            _ => match generate_request_key_hex() {
                Ok(v) => v,
                Err(err) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::Internal,
                            format!("falha ao gerar request_key via BCryptGenRandom: {err}"),
                        ),
                    )
                }
            },
        };

        let now_utc_ms = {
            let guard = match self.control.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                    )
                }
            };
            if guard.config_file.is_some() {
                return IpcResponse::err(
                    id,
                    IpcError::new(
                        IpcErrorCode::InvalidState,
                        "O worker executa os planos confirmados",
                    ),
                );
            }
            guard.clock.now_utc_ms()
        };

        let result = {
            let mut guard = match self.store.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                    )
                }
            };
            let StoreState { store, plans } = &mut *guard;
            let Some(index) = store.as_mut() else {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
                );
            };
            let _ = plans.purge_expired_plans(index);

            let ready_segments = match index.list_ready_segments_for_session(session_id) {
                Ok(s) => s,
                Err(err) => return IpcResponse::err(id, map_store_error(err)),
            };
            // Seleciona todos os segmentos `ready` que intersectam `[in_ms, out_ms)` mais o último
            // segmento imediatamente anterior ao início caso `in_ms` caia na fronteira de áudio/IDR.
            let ready_segment_ids =
                select_ready_segment_ids_for_save_last(&ready_segments, in_ms, out_ms);

            let params = CreateSaveLastParams {
                request_key: request_key.clone(),
                session_id,
                game_name,
                in_ms,
                out_ms,
                mode,
                local_path,
                created_utc_ms: now_utc_ms,
                ready_segment_ids,
                tail_snapshot_path: None,
            };

            match index.create_save_last_export(&params) {
                Ok(rec) => {
                    let pinned = index
                        .get_export_pinned_segment_ids(rec.export_id)
                        .unwrap_or_default();
                    Ok((rec, pinned))
                }
                Err(err) => Err(err),
            }
        };

        match result {
            Ok((rec, pinned)) => {
                if let Ok(mut cg) = self.control.lock() {
                    cg.last_save_last_seconds =
                        Some(((out_ms.saturating_sub(in_ms)).div_ceil(1_000)).max(1) as u32);
                }
                IpcResponse::ok(
                    id,
                    IpcResponsePayload::SaveLastJobCreated {
                        export_id: rec.export_id,
                        request_key: rec.request_key,
                        pinned_segment_ids: pinned,
                    },
                )
            }
            Err(err) => IpcResponse::err(id, map_store_error(err)),
        }
    }

    fn handle_execute_export(
        &self,
        id: u64,
        export_id: i64,
        strategy: MultiRunStrategy,
    ) -> IpcResponse {
        let (root, now_utc_ms) = {
            let guard = match self.control.lock() {
                Ok(g) => g,
                Err(_) => {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                    )
                }
            };
            let Some(root) = guard.managed_root.clone() else {
                return IpcResponse::err(
                    id,
                    IpcError::new(
                        IpcErrorCode::InvalidState,
                        "ManagedBufferRoot indisponível no roteador IPC",
                    ),
                );
            };
            (root, guard.clock.now_utc_ms())
        };

        let mut guard = match self.store.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do índice corrompido"),
                )
            }
        };
        let Some(index) = guard.store.as_mut() else {
            return IpcResponse::err(
                id,
                IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
            );
        };

        match execute_queued_export_job(index, &root, export_id, strategy, None, now_utc_ms) {
            Ok(report) => {
                let total_output_bytes: u64 = report.files.iter().map(|a| a.size_bytes).sum();
                IpcResponse::ok(
                    id,
                    IpcResponsePayload::ExportCompleted {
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
                    },
                )
            }
            Err(err) => IpcResponse::err(id, map_remux_error(err)),
        }
    }

    fn handle_voice(&self, id: u64, _action: String) -> IpcResponse {
        IpcResponse::err(
            id,
            IpcError::unsupported("discord-rpc", "Voice indisponível no MVP"),
        )
    }
    fn handle_service_toggle(
        &self,
        id: u64,
        service: OptionalService,
        _connect: bool,
    ) -> IpcResponse {
        let name = match service {
            OptionalService::Discord => "discord-rpc",
            OptionalService::GoogleDrive => "drive",
        };
        IpcResponse::err(
            id,
            IpcError::unsupported(name, "Integração indisponível no MVP"),
        )
    }
    fn handle_retry_upload(&self, id: u64, _export_id: i64) -> IpcResponse {
        IpcResponse::err(
            id,
            IpcError::unsupported("drive", "Upload indisponível no MVP"),
        )
    }
}

/// Captura a cauda do segmento ativo em memória (até `max_video_pts_90k`) em um snapshot temporário
/// privado por job (`<= 32 MiB`), persiste `tail_snapshot_path` ainda em `state='awaiting_tail'`
/// (seguro contra crash — nunca produz clipe truncado silenciosamente) e promove para `queued`.
#[allow(clippy::too_many_arguments)]
pub fn finalize_save_last_with_open_tail(
    writer: &SegmentWriter,
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    export_id: i64,
    video_assembler: &VideoFragmentAssembler,
    audio_segmenter: &AudioFragmentSegmenter,
    max_video_pts_90k: Option<u64>,
    source_mask: u8,
    now_utc_ms: i64,
) -> Result<Option<String>, StoreError> {
    let export = index
        .get_export(export_id)?
        .ok_or_else(|| StoreError::NotFound(format!("export {export_id}")))?;
    if export.state != ExportDbState::AwaitingTail {
        return Err(StoreError::InvalidState(format!(
            "export {export_id} não está em awaiting_tail (atual: {})",
            export.state.as_str()
        )));
    }
    let session_id = export.session_id.ok_or_else(|| {
        StoreError::InvalidState(format!("export {export_id} sem session_id associado"))
    })?;
    let session = index
        .get_session(session_id)?
        .ok_or_else(|| StoreError::NotFound(format!("sessão {session_id}")))?;
    let config_hash_sha256 = hex_to_32_bytes(&session.config_hash)?;

    let sealed_opt =
        video_assembler.snapshot_open_prefix_for_save_last(max_video_pts_90k, now_utc_ms)?;

    if let Some(sealed) = sealed_opt {
        let (audio_tracks, audio_trims) =
            audio_segmenter.snapshot_tracks_for_video_segment(&sealed);
        let mut tracks = Vec::with_capacity(1 + audio_tracks.len());
        tracks.push(sealed.video_track);
        tracks.extend(audio_tracks);

        let snap_req = SaveLastTailSnapshotRequest {
            export_id,
            session_id,
            seq: sealed.seq,
            run_no: sealed.run_no,
            break_reason: sealed.break_reason,
            start_ms: sealed.start_ms,
            end_ms: sealed.end_ms,
            start_utc_ms: sealed.start_utc_ms,
            end_utc_ms: sealed.end_utc_ms,
            source_mask,
            audio_trims,
            config_hash_sha256,
            tracks,
        };

        let written = match writer.write_save_last_tail_snapshot(managed_root, &snap_req) {
            Ok(w) => w,
            Err(err) => {
                // Limite de 32 MiB ou falha de E/S: nunca produz clipe truncado silenciosamente.
                let code = match &err {
                    StoreError::FragmentTooLarge { .. } => "tail_snapshot_exceeds_32mib",
                    _ => "tail_snapshot_write_failed",
                };
                let _ = index.transition_export_state(
                    export_id,
                    ExportDbState::Failed,
                    now_utc_ms,
                    Some(code),
                );
                return Err(err);
            }
        };

        // 1) Persiste `tail_snapshot_path` ainda em `awaiting_tail` (durável para crash recovery).
        index.set_export_tail_snapshot(export_id, &written.rel_path, now_utc_ms)?;
        // 2) Promove `awaiting_tail -> queued`.
        index.promote_awaiting_tail_to_queued(
            export_id,
            Some(&written.rel_path),
            &[],
            now_utc_ms,
        )?;
        return Ok(Some(written.rel_path));
    }

    // Sem amostras abertas em memória (ex.: sessão pausada ou logo após rotação): só promove se
    // houver ao menos um segmento `ready` já pinado, nunca truncando silenciosamente.
    let pinned = index.get_export_pinned_segment_ids(export_id)?;
    if pinned.is_empty() {
        let _ = index.transition_export_state(
            export_id,
            ExportDbState::Failed,
            now_utc_ms,
            Some("save_last_no_media"),
        );
        return Err(StoreError::Expired(
            "SaveLast sem segmentos prontos nem cauda ativa".to_string(),
        ));
    }
    index.promote_awaiting_tail_to_queued(export_id, None, &[], now_utc_ms)?;
    Ok(None)
}

/// Cancela um plano ou job de exportação:
/// - Se `state='planning'`, executa `DELETE` via `MonotonicPlanRegistry` (liberando pins e `UNIQUE(local_path)`).
/// - Caso contrário (`awaiting_tail`/`queued`/`remuxing`), transita para `cancelled` (trigger libera pins)
///   e remove `tail_snapshot_path` se presente.
pub fn cancel_export_job(
    index: &mut StoreIndex,
    plans: &mut MonotonicPlanRegistry,
    managed_root: Option<&ManagedBufferRoot>,
    export_id: i64,
    now_utc_ms: i64,
) -> Result<(bool, bool), StoreError> {
    let Some(export) = index.get_export(export_id)? else {
        return Err(StoreError::NotFound(format!("export {export_id}")));
    };

    if export.state == ExportDbState::Planning {
        let deleted = plans.cancel_plan(index, export_id)?;
        return Ok((deleted, false));
    }

    index.transition_export_state(
        export_id,
        ExportDbState::Cancelled,
        now_utc_ms,
        Some("cancelled_by_user"),
    )?;

    let mut tail_removed = false;
    if let (Some(root), Some(tail_rel)) = (managed_root, export.tail_snapshot_path.as_deref()) {
        tail_removed = remove_tail_snapshot(root, tail_rel).unwrap_or(false);
    }

    Ok((false, tail_removed))
}

/// Executa o ciclo completo de remux de um job confirmado (`queued -> remuxing -> local_ready`),
/// suportando cancelamento via `AtomicBool`, deduplicando snapshot de cauda caso o segmento normal
/// já tenha sido pinado, limpando `tail_snapshot_path` e liberando pins em todo estado terminal.
pub fn execute_queued_export_job(
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    export_id: i64,
    strategy: MultiRunStrategy,
    cancel_flag: Option<&AtomicBool>,
    now_utc_ms: i64,
) -> Result<RemuxOutputReport, RemuxError> {
    let export = index
        .get_export(export_id)
        .map_err(|e| RemuxError::Io(e.to_string()))?
        .ok_or_else(|| RemuxError::InvalidRange(format!("export {export_id} não encontrado")))?;

    if export.state != ExportDbState::Queued {
        return Err(RemuxError::InvalidRange(format!(
            "export {export_id} deve estar em queued para remux (estado atual: {})",
            export.state.as_str()
        )));
    }
    let session_id = export.session_id.ok_or_else(|| {
        RemuxError::InvalidRange(format!("export {export_id} sem session_id associado"))
    })?;
    let mode =
        ExportMode::from_str(&export.mode).map_err(|e| RemuxError::InvalidRange(e.to_string()))?;

    index
        .transition_export_state(export_id, ExportDbState::Remuxing, now_utc_ms, None)
        .map_err(|e| RemuxError::Io(e.to_string()))?;

    let run_result = (|| -> Result<RemuxOutputReport, RemuxError> {
        let session = index
            .get_session(session_id)
            .map_err(|e| RemuxError::Io(e.to_string()))?
            .ok_or_else(|| RemuxError::Expired(format!("sessão {session_id} ausente")))?;
        let init_abs = managed_root
            .resolve_safe_rel_path(&session.init_path)
            .map_err(|e| RemuxError::Io(e.to_string()))?;

        let pinned_ids = index
            .get_export_pinned_segment_ids(export_id)
            .map_err(|e| RemuxError::Io(e.to_string()))?;

        let mut pinned_records = Vec::with_capacity(pinned_ids.len());
        let mut pinned_seqs = std::collections::BTreeSet::new();
        for seg_id in pinned_ids {
            let seg = index
                .get_segment(seg_id)
                .map_err(|e| RemuxError::Io(e.to_string()))?
                .ok_or_else(|| RemuxError::Expired(format!("segmento pinado {seg_id} ausente")))?;
            if seg.state != SegmentDbState::Ready {
                return Err(RemuxError::Expired(format!(
                    "segmento pinado {seg_id} não está pronto ({})",
                    seg.state.as_str()
                )));
            }
            pinned_seqs.insert(seg.seq);
            pinned_records.push(seg);
        }

        let mut sources = segments_to_remux_sources(managed_root, &pinned_records)
            .map_err(|e| RemuxError::Io(e.to_string()))?;

        // Inclui o snapshot temporário de cauda (`SaveLast`) validando integridade e evitando
        // duplicação caso o mesmo `seq` já tenha sido publicado e pinado como segmento normal.
        if let Some(tail_rel) = export.tail_snapshot_path.as_deref() {
            let tail_abs = managed_root
                .resolve_safe_rel_path(tail_rel)
                .map_err(|e| RemuxError::Io(e.to_string()))?;
            let tail_bytes = std::fs::read(&tail_abs)?;
            let verified = parse_and_verify_fragment_m4s(&tail_bytes)?;
            let expected_hash = hex_to_32_bytes(&session.config_hash)?;
            if verified.metadata.session_id != session_id as u64
                || verified.metadata.config_hash_sha256 != expected_hash
            {
                return Err(RemuxError::InvalidRange(
                    "snapshot de cauda incompatível com a sessão".to_string(),
                ));
            }
            if !pinned_seqs.contains(&verified.metadata.seq) {
                sources.push(RemuxSourceFragment {
                    segment_id: None,
                    seq: verified.metadata.seq,
                    run_no: verified.metadata.run_no,
                    break_reason: verified.metadata.break_reason,
                    start_ms: verified.metadata.start_ms,
                    end_ms: verified.metadata.end_ms,
                    audio_trims: verified.metadata.audio_trims,
                    path: tail_abs,
                    is_tail_snapshot: true,
                });
            }
        }

        let plan = match plan_remux_selection(
            &init_abs,
            &sources,
            export.in_ms,
            export.out_ms,
            mode,
            strategy,
        ) {
            Ok(plan) => plan,
            Err(RemuxError::IncompatibleMultiRun(reason))
                if strategy == MultiRunStrategy::CompactWithElst && export.plan_id.is_none() =>
            {
                crate::logging::log(format!(
                    "Exportação {export_id} (SaveLast) requer divisão por trecho (SplitByRunNo): motivo={reason}"
                ));
                plan_remux_selection(
                    &init_abs,
                    &sources,
                    export.in_ms,
                    export.out_ms,
                    mode,
                    MultiRunStrategy::SplitByRunNo,
                )?
            }
            Err(err) => return Err(err),
        };
        let mut last = std::time::Instant::now();
        let mut copied = 0u64;
        crate::media::remux::execute_with_progress(
            &plan,
            Path::new(&export.local_path),
            cancel_flag,
            &mut |n| {
                copied += n as u64;
                if last.elapsed().as_millis() >= 250 {
                    let _ = index.remux_progress(export_id, copied);
                    last = std::time::Instant::now();
                }
            },
        )
    })();

    // Limpeza garantida do snapshot temporário de cauda ao atingir qualquer estado terminal.
    let cleanup_tail = |root: &ManagedBufferRoot, tail: &Option<String>| {
        if let Some(rel) = tail.as_deref() {
            let _ = remove_tail_snapshot(root, rel);
        }
    };

    match run_result {
        Ok(report) => {
            let written_paths: Vec<String> = report
                .files
                .iter()
                .map(|a| a.path.to_string_lossy().to_string())
                .collect();
            if report.files.len() > 1 {
                crate::logging::log(format!(
                    "Exportação {export_id} concluída em {} partes ({:?}): {}",
                    report.files.len(),
                    report.strategy,
                    written_paths.join(", ")
                ));
            }
            let primary_checksum = report
                .files
                .first()
                .map(|a| a.sha256_hex.as_str())
                .unwrap_or("");
            let total_output_bytes: u64 = report.files.iter().map(|a| a.size_bytes).sum();
            let _ = index.set_export_output_paths(export_id, &written_paths);
            index
                .mark_export_local_ready(
                    export_id,
                    report.actual_in_ms,
                    report.actual_out_ms,
                    total_output_bytes,
                    primary_checksum,
                    now_utc_ms,
                )
                .map_err(|e| RemuxError::Io(e.to_string()))?;
            cleanup_tail(managed_root, &export.tail_snapshot_path);
            Ok(report)
        }
        Err(RemuxError::Cancelled) => {
            let _ = index.transition_export_state(
                export_id,
                ExportDbState::Cancelled,
                now_utc_ms,
                Some("cancelled"),
            );
            cleanup_tail(managed_root, &export.tail_snapshot_path);
            Err(RemuxError::Cancelled)
        }
        Err(err) => {
            let code = match &err {
                RemuxError::Expired(_) => "expired",
                RemuxError::IncompatibleMultiRun(_) => "incompatible_multi_run",
                RemuxError::OutputAlreadyExists(_) => "output_exists",
                RemuxError::InvalidRange(_) => "invalid_range",
                _ => "remux_failed",
            };
            let _ = index.transition_export_state(
                export_id,
                ExportDbState::Failed,
                now_utc_ms,
                Some(code),
            );
            cleanup_tail(managed_root, &export.tail_snapshot_path);
            Err(err)
        }
    }
}

pub(crate) fn select_ready_segment_ids_for_save_last(
    ready_segments: &[SegmentRecord],
    in_ms: u64,
    out_ms: u64,
) -> Vec<i64> {
    let mut selected = Vec::new();
    let mut first_intersecting_idx: Option<usize> = None;

    for (idx, seg) in ready_segments.iter().enumerate() {
        if seg.end_ms > in_ms && seg.start_ms < out_ms {
            if first_intersecting_idx.is_none() {
                first_intersecting_idx = Some(idx);
            }
            selected.push(seg.segment_id);
        }
    }

    // Inclui também o segmento imediatamente anterior do mesmo `run_no` para cobrir qualquer
    // unidade AAC ou IDR de abertura na fronteira esquerda de `in_ms`.
    if let Some(first_idx) = first_intersecting_idx {
        if first_idx > 0 {
            let prev = &ready_segments[first_idx - 1];
            let first = &ready_segments[first_idx];
            if prev.run_no == first.run_no && !selected.contains(&prev.segment_id) {
                selected.insert(0, prev.segment_id);
            }
        }
    }
    selected
}

/// Margem de pré-roll (20 s, cobrindo 3–4+ segmentos de ~5 s) aplicada antes de `in_ms`
/// ao pré-filtrar arquivos `.m4s` para `PlanExport`, garantindo que a busca do IDR anterior
/// nunca falhe mesmo em GOPs longos, sem abrir centenas de segmentos distantes.
pub const PLAN_EXPORT_PREROLL_MS: u64 = 20_000;
/// Margem pós-roll (5 s) após `out_ms` para cobrir amostras de borda direita/áudio.
pub const PLAN_EXPORT_POSTROLL_MS: u64 = 5_000;

/// Pré-filtra os segmentos `ready` de uma sessão para a janela `[in_ms - 20s, out_ms + 5s]`,
/// sempre incluindo também o último segmento estritamente anterior a `in_ms` em cada `run_no`
/// presente na janela. Se o filtro resultar vazio (ex.: intervalos sintéticos), retorna todos.
pub fn filter_candidate_segments_for_plan(
    ready_segments: &[SegmentRecord],
    in_ms: u64,
    out_ms: u64,
) -> Vec<SegmentRecord> {
    if ready_segments.is_empty() {
        return Vec::new();
    }
    let window_start = in_ms.saturating_sub(PLAN_EXPORT_PREROLL_MS);
    let window_end = out_ms.saturating_add(PLAN_EXPORT_POSTROLL_MS);

    let mut ordered: Vec<SegmentRecord> = ready_segments.to_vec();
    ordered.sort_by_key(|s| (s.run_no, s.seq, s.start_ms));

    let mut include_ids = std::collections::BTreeSet::new();
    let mut prev_before_in_by_run: std::collections::BTreeMap<u32, i64> =
        std::collections::BTreeMap::new();
    let mut runs_in_window = std::collections::BTreeSet::new();

    for seg in &ordered {
        if seg.end_ms <= in_ms {
            prev_before_in_by_run.insert(seg.run_no, seg.segment_id);
        }
        if seg.end_ms >= window_start && seg.start_ms <= window_end {
            include_ids.insert(seg.segment_id);
            runs_in_window.insert(seg.run_no);
        }
    }

    for run_no in runs_in_window {
        if let Some(&prev_id) = prev_before_in_by_run.get(&run_no) {
            include_ids.insert(prev_id);
        }
    }

    let filtered: Vec<SegmentRecord> = ordered
        .into_iter()
        .filter(|s| include_ids.contains(&s.segment_id))
        .collect();
    if filtered.is_empty() {
        ready_segments.to_vec()
    } else {
        filtered
    }
}

fn segments_to_remux_sources(
    managed_root: &ManagedBufferRoot,
    segments: &[SegmentRecord],
) -> Result<Vec<RemuxSourceFragment>, StoreError> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        let abs = managed_root.resolve_safe_rel_path(&seg.rel_path)?;
        let audio_trims = match seg.audio_trim_json.as_deref() {
            Some(raw) => AudioTrimMap::from_json(raw)?,
            None => AudioTrimMap::default(),
        };
        let break_reason = match seg.break_reason.as_str() {
            "initial" => BreakReason::Initial,
            "focus" => BreakReason::Focus,
            "loss" => BreakReason::Loss,
            "device" => BreakReason::Device,
            other => {
                return Err(StoreError::InvalidState(format!(
                    "break_reason desconhecido: {other}"
                )))
            }
        };
        out.push(RemuxSourceFragment {
            segment_id: Some(seg.segment_id),
            seq: seg.seq,
            run_no: seg.run_no,
            break_reason,
            start_ms: seg.start_ms,
            end_ms: seg.end_ms,
            audio_trims,
            path: abs,
            is_tail_snapshot: false,
        });
    }
    Ok(out)
}

fn map_store_error(err: StoreError) -> IpcError {
    match err {
        StoreError::NotFound(m) => IpcError::new(IpcErrorCode::NotFound, m),
        StoreError::Expired(m) => IpcError::new(IpcErrorCode::Expired, m),
        StoreError::InvalidState(m) => IpcError::new(IpcErrorCode::InvalidState, m),
        other => IpcError::new(IpcErrorCode::Internal, other.to_string()),
    }
}

#[cfg(test)]
#[test]
fn launcher_can_request_but_cannot_confirm_window_or_read_status() {
    let router = IpcRouter::with_system_clock("secret", None, Arc::new(AtomicBool::new(false)));
    router.enable_runtime("config.json".into(), true);
    let mut session = IpcSessionState::new(42);
    let mut send = |command| {
        router
            .handle_envelope(IpcEnvelope { id: 1, command }, &mut session)
            .payload
    };
    assert!(matches!(
        send(IpcCommand::Hello {
            protocol_version: PROTOCOL_VERSION,
            auth_token: String::new(),
        }),
        IpcResponsePayload::HelloAck { .. }
    ));
    assert!(matches!(
        send(IpcCommand::GetStatus),
        IpcResponsePayload::Error(IpcError {
            code: IpcErrorCode::Unauthorized,
            ..
        })
    ));
    for request_count in 1..=2 {
        assert!(
            matches!(send(IpcCommand::OpenUi { foreground_allowed: false }),
            IpcResponsePayload::UiOpenAccepted { request_count: n, .. } if n == request_count)
        );
        let check = IpcCommand::UiWindowStatus { request_count };
        assert!(matches!(
            send(check.clone()),
            IpcResponsePayload::UiWindowStatus { visible: false }
        ));
        router.confirm_ui_visible(request_count);
        assert!(matches!(
            send(check),
            IpcResponsePayload::UiWindowStatus { visible: true }
        ));
    }
}

fn map_remux_error(err: RemuxError) -> IpcError {
    match err {
        RemuxError::Expired(m) => IpcError::new(IpcErrorCode::Expired, m),
        RemuxError::InvalidRange(m) => IpcError::new(IpcErrorCode::InvalidRequest, m),
        RemuxError::IncompatibleMultiRun(m) => IpcError::new(IpcErrorCode::InvalidState, m),
        RemuxError::OutputAlreadyExists(m) => IpcError::new(IpcErrorCode::InvalidState, m),
        RemuxError::Cancelled => IpcError::new(IpcErrorCode::InvalidState, err.to_string()),
        other => IpcError::new(IpcErrorCode::Internal, other.to_string()),
    }
}
