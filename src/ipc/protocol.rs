use crate::daemon::clock::{Clock, SystemClock};
use crate::store::index::{CreateExportPlanParams, ExportMode, ExportRecord, StoreIndex};
use crate::store::retention::{MonotonicPlanRegistry, DEFAULT_PLAN_TTL_MS};
use crate::{generate_request_key_hex, generate_uuid_v4, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Limite rígido de payload JSON por quadro IPC (1 MiB) para evitar alocação abusiva.
pub const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Solicita abertura/foco da janela `--ui`.
    /// Exige `AllowSetForegroundWindow(daemon_pid)` prévio do cliente (`foreground_allowed == true`).
    OpenUi {
        foreground_allowed: bool,
    },
    ToggleRecording,
    SaveLast {
        seconds: u32,
        #[serde(default)]
        upload: bool,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcEnvelope {
    pub id: u64,
    pub command: IpcCommand,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    ExportPlanCreated {
        export_id: i64,
        plan_id: String,
        request_key: String,
    },
    ExportPlanConfirmed {
        export_id: i64,
        upload: bool,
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
    Error(IpcError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    client_pid: u32,
}

impl IpcSessionState {
    pub fn new(client_pid: u32) -> Self {
        Self {
            authenticated: false,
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
    let payload = serde_json::to_vec(value)
        .map_err(|e| IpcError::new(IpcErrorCode::Internal, format!("erro ao serializar IPC: {e}")))?;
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

struct RouterInner {
    store: Option<StoreIndex>,
    plans: MonotonicPlanRegistry,
    recording_active: bool,
    ui_open_requests: u64,
    last_save_last_seconds: Option<u32>,
    wgc_yellow_border_mandatory: bool,
    capture_diagnostic: Option<String>,
}

/// Roteador IPC do daemon: autentica conexões, aplica fronteira de features opcionais
/// e sincroniza operações de planos `planning` (`DELETE` no SQLite) e controle `allow_exit`.
pub struct IpcRouter {
    auth_token: String,
    daemon_pid: u32,
    allow_exit: Arc<AtomicBool>,
    inner: Mutex<RouterInner>,
}

impl IpcRouter {
    pub fn new(
        auth_token: impl Into<String>,
        store: Option<StoreIndex>,
        clock: Arc<dyn Clock>,
        allow_exit: Arc<AtomicBool>,
    ) -> Self {
        Self {
            auth_token: auth_token.into(),
            daemon_pid: std::process::id(),
            allow_exit,
            inner: Mutex::new(RouterInner {
                store,
                plans: MonotonicPlanRegistry::new(clock),
                recording_active: false,
                ui_open_requests: 0,
                last_save_last_seconds: None,
                wgc_yellow_border_mandatory: false,
                capture_diagnostic: None,
            }),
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
            .inner
            .lock()
            .map_err(|_| IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"))?;
        let RouterInner { store, plans, .. } = &mut *guard;
        let index = store
            .as_mut()
            .ok_or_else(|| IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"))?;
        Ok(f(index, plans))
    }

    pub fn status_snapshot(&self) -> Result<DaemonStatusSnapshot, IpcError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"))?;
        Ok(DaemonStatusSnapshot {
            protocol_version: PROTOCOL_VERSION,
            daemon_pid: self.daemon_pid,
            recording_active: guard.recording_active,
            ui_open_requests: guard.ui_open_requests,
            active_plan_count: guard.plans.active_plan_count(),
            allow_exit: self.allow_exit.load(Ordering::SeqCst),
            discord_rpc_compiled: cfg!(feature = "discord-rpc"),
            drive_compiled: cfg!(feature = "drive"),
            last_save_last_seconds: guard.last_save_last_seconds,
            wgc_yellow_border_mandatory: guard.wgc_yellow_border_mandatory,
            capture_diagnostic: guard.capture_diagnostic.clone(),
        })
    }

    pub fn set_recording_active(&self, active: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.recording_active = active;
        }
    }

    pub fn set_wgc_yellow_border_mandatory(&self, mandatory: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.wgc_yellow_border_mandatory = mandatory;
        }
    }

    pub fn set_capture_diagnostic(&self, diagnostic: Option<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.capture_diagnostic = diagnostic;
        }
    }

    pub fn toggle_recording_local(&self) -> bool {
        if let Ok(mut guard) = self.inner.lock() {
            guard.recording_active = !guard.recording_active;
            guard.recording_active
        } else {
            false
        }
    }

    pub fn record_save_last_local(&self, seconds: u32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.last_save_last_seconds = Some(seconds);
        }
    }

    pub fn ui_open_requests(&self) -> u64 {
        self.inner.lock().map(|g| g.ui_open_requests).unwrap_or(0)
    }

    /// Chamado quando um cliente autenticado desconecta abruptamente do Named Pipe:
    /// executa `DELETE` em todos os planos `planning` não confirmados (Revisão 2.1).
    pub fn on_client_disconnected(&self, was_authenticated: bool) -> usize {
        if !was_authenticated {
            return 0;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return 0;
        };
        let RouterInner { store, plans, .. } = &mut *guard;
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
            if !constant_time_eq(auth_token.as_bytes(), self.auth_token.as_bytes()) {
                return IpcResponse::err(
                    id,
                    IpcError::new(
                        IpcErrorCode::Unauthorized,
                        "token de autenticação IPC inválido",
                    ),
                );
            }
            session.authenticated = true;
            return IpcResponse::ok(
                id,
                IpcResponsePayload::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    daemon_pid: self.daemon_pid,
                    client_pid: session.client_pid,
                },
            );
        }

        if !session.authenticated {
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
            IpcCommand::OpenUi { foreground_allowed } => {
                if !foreground_allowed {
                    return IpcResponse::err(
                        id,
                        IpcError::new(
                            IpcErrorCode::ForegroundHandoffRequired,
                            "OpenUi exige AllowSetForegroundWindow(daemon_pid) prévio",
                        ),
                    );
                }
                match self.inner.lock() {
                    Ok(mut guard) => {
                        guard.ui_open_requests = guard.ui_open_requests.saturating_add(1);
                        IpcResponse::ok(
                            id,
                            IpcResponsePayload::UiOpenAccepted {
                                daemon_pid: self.daemon_pid,
                                request_count: guard.ui_open_requests,
                            },
                        )
                    }
                    Err(_) => IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                    ),
                }
            }
            IpcCommand::ToggleRecording => match self.inner.lock() {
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
                if upload && !cfg!(feature = "drive") {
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
                match self.inner.lock() {
                    Ok(mut guard) => {
                        guard.last_save_last_seconds = Some(seconds);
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
                if upload && !cfg!(feature = "drive") {
                    return IpcResponse::err(
                        id,
                        IpcError::unsupported(
                            "drive",
                            "upload em ConfirmExportPlan indisponível sem a feature `drive`",
                        ),
                    );
                }
                let mut guard = match self.inner.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        return IpcResponse::err(
                            id,
                            IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                        )
                    }
                };
                let RouterInner { store, plans, .. } = &mut *guard;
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
            IpcCommand::ReleasePlan { export_id } => {
                let mut guard = match self.inner.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        return IpcResponse::err(
                            id,
                            IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                        )
                    }
                };
                let RouterInner { store, plans, .. } = &mut *guard;
                let Some(index) = store.as_mut() else {
                    return IpcResponse::err(
                        id,
                        IpcError::new(IpcErrorCode::InvalidState, "StoreIndex indisponível"),
                    );
                };
                match plans.cancel_plan(index, export_id) {
                    Ok(deleted) => IpcResponse::ok(
                        id,
                        IpcResponsePayload::PlanReleased { export_id, deleted },
                    ),
                    Err(err) => IpcResponse::err(id, map_store_error(err)),
                }
            }
            IpcCommand::ReleaseAllUnconfirmedPlans => {
                let mut guard = match self.inner.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        return IpcResponse::err(
                            id,
                            IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                        )
                    }
                };
                let RouterInner { store, plans, .. } = &mut *guard;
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
        }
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

        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => {
                return IpcResponse::err(
                    id,
                    IpcError::new(IpcErrorCode::Internal, "lock do roteador corrompido"),
                )
            }
        };
        let RouterInner { store, plans, .. } = &mut *guard;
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

    fn handle_voice(&self, id: u64, action: String) -> IpcResponse {
        #[cfg(not(feature = "discord-rpc"))]
        {
            let _ = action;
            IpcResponse::err(
                id,
                IpcError::unsupported(
                    "discord-rpc",
                    "comando Voice indisponível sem a feature `discord-rpc`",
                ),
            )
        }
        #[cfg(feature = "discord-rpc")]
        {
            IpcResponse::ok(
                id,
                IpcResponsePayload::OptionalFeatureAccepted {
                    feature: "discord-rpc".to_string(),
                    detail: format!("Voice({action}) habilitado na compilação (execução em B11)"),
                },
            )
        }
    }

    fn handle_service_toggle(
        &self,
        id: u64,
        service: OptionalService,
        connect: bool,
    ) -> IpcResponse {
        let verb = if connect { "Connect" } else { "Disconnect" };
        match service {
            OptionalService::Discord => {
                #[cfg(not(feature = "discord-rpc"))]
                {
                    IpcResponse::err(
                        id,
                        IpcError::unsupported(
                            "discord-rpc",
                            format!("comando {verb}(Discord) indisponível sem a feature `discord-rpc`"),
                        ),
                    )
                }
                #[cfg(feature = "discord-rpc")]
                {
                    IpcResponse::ok(
                        id,
                        IpcResponsePayload::OptionalFeatureAccepted {
                            feature: "discord-rpc".to_string(),
                            detail: format!("{verb}(Discord) habilitado na compilação (execução em B11)"),
                        },
                    )
                }
            }
            OptionalService::GoogleDrive => {
                #[cfg(not(feature = "drive"))]
                {
                    IpcResponse::err(
                        id,
                        IpcError::unsupported(
                            "drive",
                            format!("comando {verb}(GoogleDrive) indisponível sem a feature `drive`"),
                        ),
                    )
                }
                #[cfg(feature = "drive")]
                {
                    IpcResponse::ok(
                        id,
                        IpcResponsePayload::OptionalFeatureAccepted {
                            feature: "drive".to_string(),
                            detail: format!(
                                "{verb}(GoogleDrive) habilitado na compilação (execução em B12-B13)"
                            ),
                        },
                    )
                }
            }
        }
    }

    fn handle_retry_upload(&self, id: u64, export_id: i64) -> IpcResponse {
        #[cfg(not(feature = "drive"))]
        {
            let _ = export_id;
            IpcResponse::err(
                id,
                IpcError::unsupported(
                    "drive",
                    "comando RetryUpload indisponível sem a feature `drive`",
                ),
            )
        }
        #[cfg(feature = "drive")]
        {
            IpcResponse::ok(
                id,
                IpcResponsePayload::OptionalFeatureAccepted {
                    feature: "drive".to_string(),
                    detail: format!(
                        "RetryUpload({export_id}) habilitado na compilação (execução em B12-B13)"
                    ),
                },
            )
        }
    }
}

fn map_store_error(err: crate::store::index::StoreError) -> IpcError {
    use crate::store::index::StoreError;
    match err {
        StoreError::NotFound(m) => IpcError::new(IpcErrorCode::NotFound, m),
        StoreError::Expired(m) => IpcError::new(IpcErrorCode::Expired, m),
        StoreError::InvalidState(m) => IpcError::new(IpcErrorCode::InvalidState, m),
        other => IpcError::new(IpcErrorCode::Internal, other.to_string()),
    }
}
