use crate::events::TauriEventSink;
use crate::lifecycle::{
    run_shutdown_with_watchdog, webview2_data_directory, CloseDecision, CreationCompleteDecision,
    CreationFailedDecision, DestroyedDecision, ExitDecision, MainWindowStateMachine, OpenDecision,
    MAIN_WINDOW_LABEL, VOLUNTARY_SHUTDOWN_TIMEOUT, WEBVIEW2_BROWSER_ARGS,
};
use crate::media::MediaReadPool;
use crate::win32::{
    enumerate_open_windows, pick_executables_sta, pick_folder_sta, reveal_file_in_explorer,
    show_webview2_runtime_error_dialog, OpenWindowDto, SessionShutdownMonitor,
};
use izanagi_core::audio::microphone::OnDemandMicMeter;
use izanagi_core::audio::vu::{MicVuMeterState, VuBand};
use izanagi_core::engine::{AppConfig, ConfigPatch};
use izanagi_core::media::projection::extract_init_codecs_info;
use izanagi_core::media::{AudioTrimMap, MultiRunStrategy};
use izanagi_core::store::index::{
    ExportDbState, ExportMode, ExportOutcomeRecord, GameRecord, StoreIndex, ThumbnailCursor,
    TimelineCursor, TimelinePage,
};
use izanagi_core::{
    AutostartStatus, Command, CommandReply, CoreHandle, GlobalShortcutManager, IzanagiEngine,
    MediaReader, ShortcutBinding, Snapshot, SuggestedGameAction, SuggestedGameInfo,
    ThumbnailDescriptor,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::ipc::Channel;
use tauri::{Manager, State, WebviewWindow};

/// Timeout padrão para chamadas curtas ao ator do `izanagi-core`.
const CORE_CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout para planejamento/confirmação de exportação.
const EXPORT_PLAN_TIMEOUT: Duration = Duration::from_secs(15);
/// Limite duro de segmentos por página em `get_playback_manifest` (Spec §3.2).
pub const PLAYBACK_MANIFEST_MAX_SEGMENTS: usize = 256;
/// Limite duro em bytes (~256 KiB) do JSON de resposta de `get_playback_manifest` (Spec §3.2).
pub const PLAYBACK_MANIFEST_MAX_BYTES: usize = 256 * 1024;
/// Intervalo de coalescência do teste de microfone (20 Hz = 50 ms).
const MIC_TEST_INTERVAL: Duration = Duration::from_millis(50);

struct ActiveMicTest {
    test_id: u64,
    generation: u64,
    stop_flag: Arc<AtomicBool>,
}

/// Controlador idempotente do teste de microfone com ciclo de vida amarrado a `main` e ao `Channel`.
#[derive(Default)]
pub struct MicTestController {
    next_id: AtomicU64,
    active: Mutex<Option<ActiveMicTest>>,
}

impl MicTestController {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            active: Mutex::new(None),
        }
    }

    /// Para qualquer teste anterior e registra um novo teste vinculado a `generation`.
    pub fn start_new(&self, generation: u64) -> (u64, Arc<AtomicBool>) {
        let test_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let stop_flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.active.lock() {
            if let Some(prev) = guard.take() {
                prev.stop_flag.store(true, Ordering::Release);
            }
            *guard = Some(ActiveMicTest {
                test_id,
                generation,
                stop_flag: Arc::clone(&stop_flag),
            });
        }
        (test_id, stop_flag)
    }

    /// Para o teste ativo (idempotente; se `expected_test_id` for `Some`, só para se coincidir).
    pub fn stop(&self, expected_test_id: Option<u64>) -> bool {
        let Ok(mut guard) = self.active.lock() else {
            return false;
        };
        let should_stop = match (guard.as_ref(), expected_test_id) {
            (Some(active), Some(id)) => active.test_id == id,
            (Some(_), None) => true,
            (None, _) => false,
        };
        if should_stop {
            if let Some(active) = guard.take() {
                active.stop_flag.store(true, Ordering::Release);
            }
            true
        } else {
            false
        }
    }

    /// Para qualquer teste vinculado à geração destruída (chamado em `WindowEvent::Destroyed`).
    pub fn stop_for_generation(&self, generation: u64) {
        if let Ok(mut guard) = self.active.lock() {
            if guard.as_ref().is_some_and(|a| a.generation == generation) {
                if let Some(active) = guard.take() {
                    active.stop_flag.store(true, Ordering::Release);
                }
            }
        }
    }

    /// Para incondicionalmente qualquer teste em andamento (shutdown).
    pub fn stop_all(&self) {
        let _ = self.stop(None);
    }

    pub fn is_active(&self) -> bool {
        self.active.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn active_generation(&self) -> Option<u64> {
        self.active
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|a| a.generation))
    }
}

/// Estado gerenciado pelo Tauri durante todo o ciclo residente do processo.
pub struct AppState {
    pub handle: CoreHandle,
    pub engine: Arc<Mutex<Option<IzanagiEngine>>>,
    pub media_pool: Arc<MediaReadPool>,
    pub event_sink: Arc<TauriEventSink>,
    pub lifecycle: Arc<Mutex<MainWindowStateMachine>>,
    pub mic_test: Arc<MicTestController>,
    pub dialog_in_flight: Arc<AtomicBool>,
    pub shortcuts_manager: Arc<Mutex<Option<GlobalShortcutManager>>>,
    pub daemon_lock: Arc<Mutex<Option<std::fs::File>>>,
    pub session_monitor: Arc<Mutex<Option<SessionShutdownMonitor>>>,
}

impl AppState {
    pub fn is_shutting_down(&self) -> bool {
        self.lifecycle
            .lock()
            .map(|sm| sm.is_shutting_down())
            .unwrap_or(true)
    }

    pub fn allow_exit(&self) -> bool {
        self.lifecycle
            .lock()
            .map(|sm| sm.allow_exit())
            .unwrap_or(false)
    }

    pub fn active_main_generation(&self) -> Option<u64> {
        self.lifecycle
            .lock()
            .ok()
            .and_then(|sm| sm.active_generation())
    }
}

fn ensure_main_caller(window: &WebviewWindow, state: &AppState) -> Result<u64, String> {
    if window.label() != MAIN_WINDOW_LABEL {
        return Err("comando permitido apenas para a janela principal".to_string());
    }
    if state.is_shutting_down() {
        return Err("aplicação em encerramento".to_string());
    }
    state
        .active_main_generation()
        .ok_or_else(|| "janela principal não está ativa".to_string())
}

fn parse_i64_str(raw: &str, field: &str) -> Result<i64, String> {
    raw.trim()
        .parse::<i64>()
        .map_err(|_| format!("campo `{field}` inválido (esperado inteiro decimal de 64 bits)"))
}

fn parse_u64_str(raw: &str, field: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .map_err(|_| format!("campo `{field}` inválido (esperado inteiro sem sinal de 64 bits)"))
}

// ---------------------------------------------------------------------------
// Orquestração de ciclo de vida de `main` e encerramento voluntário (Spec §3.1)
// ---------------------------------------------------------------------------

/// Abre ou foca a janela `main` respeitando rigorosamente a máquina de estados
/// (`Ausente -> Criando -> Aberta -> Destruindo -> Ausente`).
pub fn open_or_focus_main(app: &tauri::AppHandle, state: &AppState) {
    let decision = {
        let Ok(mut sm) = state.lifecycle.lock() else {
            return;
        };
        sm.request_open()
    };

    match decision {
        OpenDecision::FocusExisting { .. } => {
            let app_clone = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(w) = app_clone.get_webview_window(MAIN_WINDOW_LABEL) {
                    let _ = w.unminimize();
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            });
        }
        OpenDecision::CreateWindow { generation } => {
            let app_clone = app.clone();
            let _ = app.run_on_main_thread(move || {
                create_main_window_on_ui_thread(&app_clone, generation);
            });
        }
        OpenDecision::AlreadyCreating { .. }
        | OpenDecision::QueuedReopen { .. }
        | OpenDecision::IgnoredShuttingDown => {}
    }
}

fn create_main_window_on_ui_thread(app: &tauri::AppHandle, generation: u64) {
    let Some(win_cfg) = app.config().app.windows.first().cloned() else {
        let state = app.state::<AppState>();
        handle_creation_failure(app, &state, generation, "configuração da janela main ausente");
        return;
    };

    let data_dir = webview2_data_directory();
    let _ = std::fs::create_dir_all(&data_dir);

    let build_res = tauri::WebviewWindowBuilder::from_config(app, &win_cfg).and_then(|builder| {
        builder
            .data_directory(data_dir)
            .additional_browser_args(WEBVIEW2_BROWSER_ARGS)
            .visible(false)
            .build()
    });

    let state = app.state::<AppState>();
    let window = match build_res {
        Ok(w) => w,
        Err(err) => {
            handle_creation_failure(app, &state, generation, &err.to_string());
            return;
        }
    };

    let app_for_events = app.clone();
    window.on_window_event(move |event| {
        let st = app_for_events.state::<AppState>();
        match event {
            tauri::WindowEvent::CloseRequested { .. } => {
                // Não previne o fechamento: o botão X / Alt+F4 destrói `main` para devolver RAM.
                if let Ok(mut sm) = st.lifecycle.lock() {
                    sm.on_native_close_requested();
                }
            }
            tauri::WindowEvent::Destroyed => {
                handle_main_window_destroyed(&app_for_events, &st, Some(generation));
            }
            _ => {}
        }
    });

    let decision = {
        let Ok(mut sm) = state.lifecycle.lock() else {
            return;
        };
        sm.on_creation_complete(generation)
    };

    match decision {
        CreationCompleteDecision::ShowAndFocus { .. } => {
            let _ = window.show();
            let _ = window.set_focus();
        }
        CreationCompleteDecision::DestroySilently { .. }
        | CreationCompleteDecision::StaleGeneration => {
            // Descarta a janela sem jamais exibi-la, de forma assíncrona.
            let app_clone = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(w) = app_clone.get_webview_window(MAIN_WINDOW_LABEL) {
                    let _ = w.destroy();
                }
            });
        }
    }
}

fn handle_creation_failure(
    app: &tauri::AppHandle,
    state: &AppState,
    generation: u64,
    detail: &str,
) {
    let decision = {
        let Ok(mut sm) = state.lifecycle.lock() else {
            return;
        };
        sm.on_creation_failed(generation)
    };

    let detail_owned = detail.to_string();
    let _ = std::thread::Builder::new()
        .name("izanagi-webview2-alert".to_string())
        .spawn(move || {
            show_webview2_runtime_error_dialog(&detail_owned);
        });

    if let CreationFailedDecision::ResetToAbsent {
        should_reopen,
        ready_to_shutdown_engine,
    } = decision
    {
        if ready_to_shutdown_engine {
            dispatch_engine_shutdown_and_exit(app, state);
        } else if should_reopen {
            open_or_focus_main(app, state);
        }
    }
}

/// Solicita destruir `main` para retornar à bandeja (nunca chama `hide()`).
pub fn request_send_to_tray(app: &tauri::AppHandle, state: &AppState) {
    let decision = {
        let Ok(mut sm) = state.lifecycle.lock() else {
            return;
        };
        sm.request_send_to_tray()
    };

    if let CloseDecision::DestroyWindowAsync { .. } = decision {
        let app_clone = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Some(w) = app_clone.get_webview_window(MAIN_WINDOW_LABEL) {
                let _ = w.destroy();
            }
        });
    }
}

/// Executa limpeza determinística após `WindowEvent::Destroyed` de `main`:
/// 1) Encerra teste de microfone vinculado à geração;
/// 2) Libera planos de exportação não confirmados (`planning`) e pins (exportações confirmadas sobrevivem!);
/// 3) Avança máquina de estados para `Ausente`, iniciando shutdown do motor ou reabertura coalescida.
pub fn handle_main_window_destroyed(
    app: &tauri::AppHandle,
    state: &AppState,
    generation: Option<u64>,
) {
    if let Some(gen) = generation {
        state.mic_test.stop_for_generation(gen);
    } else {
        state.mic_test.stop_all();
    }

    // Libera exclusivamente planos não confirmados (`planning`); `queued`/`remuxing` permanecem intactos.
    let _ = state.handle.submit(Command::ReleaseAllUnconfirmedPlans);

    let decision = {
        let Ok(mut sm) = state.lifecycle.lock() else {
            return;
        };
        sm.on_destroyed(generation)
    };

    if let DestroyedDecision::TransitionedToAbsent {
        invalidated_generation,
        should_reopen,
        ready_to_shutdown_engine,
    } = decision
    {
        state.mic_test.stop_for_generation(invalidated_generation);
        if ready_to_shutdown_engine {
            dispatch_engine_shutdown_and_exit(app, state);
        } else if should_reopen {
            open_or_focus_main(app, state);
        }
    }
}

/// Encerramento voluntário (`Sair` na bandeja ou `WM_ENDSESSION` confirmado):
/// destrói `main` primeiro (aguardando `Destroyed`) e só então executa `engine.shutdown()`
/// em worker dedicado com temporizador independente de 10 s.
pub fn begin_voluntary_shutdown(app: &tauri::AppHandle, state: &AppState) {
    let decision = {
        let Ok(mut sm) = state.lifecycle.lock() else {
            return;
        };
        sm.request_exit()
    };

    match decision {
        ExitDecision::AlreadyShuttingDown => {}
        ExitDecision::ShutdownEngineNow => {
            dispatch_engine_shutdown_and_exit(app, state);
        }
        ExitDecision::WaitForDestroyThenShutdown {
            dispatch_destroy_async,
            ..
        } => {
            if dispatch_destroy_async {
                let app_clone = app.clone();
                let _ = app.run_on_main_thread(move || {
                    if let Some(w) = app_clone.get_webview_window(MAIN_WINDOW_LABEL) {
                        let _ = w.destroy();
                    } else {
                        let st = app_clone.state::<AppState>();
                        handle_main_window_destroyed(&app_clone, &st, None);
                    }
                });
            }
        }
    }
}

/// Encerramento imediato dentro do prazo do Windows ao receber `WM_ENDSESSION` (`wparam != 0`),
/// sem exibir diálogos e desligando o motor de forma síncrona/segura.
pub fn handle_os_end_session_confirmed(app: &tauri::AppHandle, state: &AppState) {
    state.mic_test.stop_all();
    state.event_sink.unbind_app();
    if let Ok(mut sm) = state.lifecycle.lock() {
        sm.prepare_for_os_session_end();
        let _ = sm.request_exit();
        sm.mark_allow_exit();
    }
    if let Ok(mut shortcuts) = state.shortcuts_manager.lock() {
        shortcuts.take();
    }
    state.media_pool.shutdown();
    if let Ok(mut engine_guard) = state.engine.lock() {
        if let Some(engine) = engine_guard.take() {
            let _ = engine.shutdown();
        }
    }
    if let Ok(mut lock_guard) = state.daemon_lock.lock() {
        lock_guard.take();
    }
    app.exit(0);
}

fn dispatch_engine_shutdown_and_exit(app: &tauri::AppHandle, state: &AppState) {
    state.mic_test.stop_all();
    state.event_sink.unbind_app();

    let engine_slot = Arc::clone(&state.engine);
    let media_pool = Arc::clone(&state.media_pool);
    let shortcuts_slot = Arc::clone(&state.shortcuts_manager);
    let daemon_lock_slot = Arc::clone(&state.daemon_lock);
    let monitor_slot = Arc::clone(&state.session_monitor);
    let lifecycle = Arc::clone(&state.lifecycle);
    let app_for_exit = app.clone();

    run_shutdown_with_watchdog(
        VOLUNTARY_SHUTDOWN_TIMEOUT,
        move || {
            if let Ok(mut shortcuts) = shortcuts_slot.lock() {
                shortcuts.take();
            }
            if let Ok(mut monitor) = monitor_slot.lock() {
                if let Some(mut m) = monitor.take() {
                    m.stop();
                }
            }
            // Fecha conexões RO SQLite dos 4 workers antes do checkpoint/fechamento do motor.
            media_pool.shutdown();

            if let Ok(mut guard) = engine_slot.lock() {
                if let Some(engine) = guard.take() {
                    let _ = engine.shutdown();
                }
            }

            // Só solta `daemon.lock` após `engine.shutdown()` concluir.
            if let Ok(mut lock_guard) = daemon_lock_slot.lock() {
                lock_guard.take();
            }
        },
        move |exit_code| {
            if let Ok(mut sm) = lifecycle.lock() {
                sm.mark_allow_exit();
            }
            app_for_exit.exit(exit_code);
        },
    );
}

// ---------------------------------------------------------------------------
// DTOs de fronteira Tauri (IDs/timestamps 64-bit em string decimal, JS-safe)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotDto {
    pub protocol_version: u32,
    pub event_seq: String,
    pub config_revision: String,
    pub recording_active: bool,
    pub active_plan_count: usize,
    pub active_export_ids: Vec<String>,
    pub discord_rpc_compiled: bool,
    pub drive_compiled: bool,
    pub last_save_last_seconds: Option<u32>,
    pub capture_diagnostic: Option<String>,
    pub managed_bytes: String,
    pub free_volume_bytes: String,
    pub active_session_id: Option<String>,
    pub active_game_name: Option<String>,
    pub active_session_state: Option<String>,
    pub pending_suggested_game: Option<SuggestedGameInfo>,
    pub ready_segments_count: String,
    pub latest_segment_id: String,
    pub storage_generation: String,
    pub buffer_root: String,
    pub export_root: String,
}

impl SnapshotDto {
    pub fn from_snapshot_with_seq(s: Snapshot, event_seq: u64) -> Self {
        let mut dto = Self::from(s);
        dto.event_seq = event_seq.to_string();
        dto
    }
}

impl From<Snapshot> for SnapshotDto {
    fn from(s: Snapshot) -> Self {
        Self {
            protocol_version: s.protocol_version,
            event_seq: "0".to_string(),
            config_revision: s.config_revision.to_string(),
            recording_active: s.recording_active,
            active_plan_count: s.active_plan_count,
            active_export_ids: s
                .active_export_ids
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
            discord_rpc_compiled: s.discord_rpc_compiled,
            drive_compiled: s.drive_compiled,
            last_save_last_seconds: s.last_save_last_seconds,
            capture_diagnostic: s.capture_diagnostic,
            managed_bytes: s.managed_bytes.to_string(),
            free_volume_bytes: s.free_volume_bytes.to_string(),
            active_session_id: s.active_session_id.map(|id| id.to_string()),
            active_game_name: s.active_game_name,
            active_session_state: s.active_session_state,
            pending_suggested_game: s.pending_suggested_game,
            ready_segments_count: s.ready_segments_count.to_string(),
            latest_segment_id: s.latest_segment_id.to_string(),
            storage_generation: s.storage_generation.to_string(),
            buffer_root: s.buffer_root.to_string_lossy().into_owned(),
            export_root: s.export_root.to_string_lossy().into_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingStateDto {
    pub recording_active: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveLastDto {
    pub seconds: u32,
    pub upload: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineCursorDto {
    pub start_utc_ms: String,
    pub segment_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineCursorOutDto {
    pub start_utc_ms: String,
    pub segment_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryTimelineRequest {
    pub from_utc_ms: String,
    pub to_utc_ms: String,
    pub cursor: Option<TimelineCursorDto>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineSegmentDto {
    pub segment_id: String,
    pub session_id: String,
    pub seq: u32,
    pub run_no: u32,
    pub break_reason: String,
    pub start_ms: String,
    pub end_ms: String,
    pub start_utc_ms: String,
    pub end_utc_ms: String,
    pub size_bytes: String,
    pub source_mask: u8,
    pub game_id: String,
    pub exe_key: String,
    pub game_display_name: String,
    pub game_color_rgb: u32,
    pub session_state: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelinePageDto {
    pub storage_generation: String,
    pub items: Vec<TimelineSegmentDto>,
    pub next_cursor: Option<TimelineCursorOutDto>,
    pub has_more: bool,
}

fn timeline_page_to_dto(page: TimelinePage, storage_generation: u64) -> TimelinePageDto {
    TimelinePageDto {
        storage_generation: storage_generation.to_string(),
        items: page
            .items
            .into_iter()
            .map(|e| TimelineSegmentDto {
                segment_id: e.segment.segment_id.to_string(),
                session_id: e.segment.session_id.to_string(),
                seq: e.segment.seq,
                run_no: e.segment.run_no,
                break_reason: e.segment.break_reason,
                start_ms: e.segment.start_ms.to_string(),
                end_ms: e.segment.end_ms.to_string(),
                start_utc_ms: e.segment.start_utc_ms.to_string(),
                end_utc_ms: e.segment.end_utc_ms.to_string(),
                size_bytes: e.segment.size_bytes.to_string(),
                source_mask: e.segment.source_mask,
                game_id: e.game_id.to_string(),
                exe_key: e.exe_key,
                game_display_name: e.game_display_name,
                game_color_rgb: e.game_color_rgb,
                session_state: e.session_state.as_str().to_string(),
                width: e.width,
                height: e.height,
            })
            .collect(),
        next_cursor: page.next_cursor.map(|c| TimelineCursorOutDto {
            start_utc_ms: c.start_utc_ms.to_string(),
            segment_id: c.segment_id.to_string(),
        }),
        has_more: page.has_more,
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThumbnailCursorDto {
    pub timestamp_ms: String,
    pub thumbnail_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThumbnailCursorOutDto {
    pub timestamp_ms: String,
    pub thumbnail_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListThumbnailsRequest {
    pub session_id: String,
    pub from_ms: String,
    pub to_ms: String,
    pub cursor: Option<ThumbnailCursorDto>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThumbnailItemDto {
    pub thumbnail_id: String,
    pub segment_id: String,
    pub session_id: String,
    pub timestamp_ms: String,
    pub width: u32,
    pub height: u32,
    pub size_bytes: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThumbnailsPageDto {
    pub storage_generation: String,
    pub items: Vec<ThumbnailItemDto>,
    pub next_cursor: Option<ThumbnailCursorOutDto>,
    pub has_more: bool,
}

fn thumbnail_to_dto(t: ThumbnailDescriptor, storage_generation: u64) -> ThumbnailItemDto {
    ThumbnailItemDto {
        thumbnail_id: t.thumbnail_id.to_string(),
        segment_id: t.segment_id.to_string(),
        session_id: t.session_id.to_string(),
        timestamp_ms: t.timestamp_ms.to_string(),
        width: t.width,
        height: t.height,
        size_bytes: t.size_bytes.to_string(),
        url: format!(
            "/v1/{storage_generation}/{}/thumbs/{}.jpg",
            t.session_id, t.thumbnail_id
        ),
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackManifestRequest {
    pub session_id: String,
    pub after_seq: Option<u32>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackRunInfoDto {
    pub run_no: u32,
    pub first_seq: u32,
    pub last_seq: u32,
    pub start_ms: String,
    pub end_ms: String,
    pub break_reason: String,
    pub metadata_version: i32,
    /// `priming_do_run` consolidado do primeiro segmento do run com `audio_trim_json.mix.start_samples`.
    pub priming_samples: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackSegmentDto {
    pub segment_id: String,
    pub seq: u32,
    pub run_no: u32,
    pub break_reason: String,
    pub start_ms: String,
    pub end_ms: String,
    pub start_utc_ms: String,
    pub end_utc_ms: String,
    pub size_bytes: String,
    pub source_mask: u8,
    pub audio_trim_start_samples: u32,
    pub audio_trim_end_samples: u32,
    pub metadata_version: i32,
    pub video_url: String,
    pub audio_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackManifestDto {
    pub storage_generation: String,
    pub session_id: String,
    pub session_state: String,
    pub config_hash: String,
    pub width: u32,
    pub height: u32,
    pub video_codec: String,
    pub audio_codec: String,
    pub video_init_url: String,
    pub audio_init_url: String,
    pub runs: Vec<PlaybackRunInfoDto>,
    pub segments: Vec<PlaybackSegmentDto>,
    pub next_after_seq: Option<u32>,
    pub has_more: bool,
}

/// Constrói o manifesto paginado de reprodução de uma sessão a partir do `MediaReader`
/// (sem segurar lock do motor, sem caminhos absolutos do buffer, com codecs reais do `init.mp4`,
/// `priming_do_run` consolidado por run e orçamento duplo: `<= 256` segmentos e `<= 256 KiB`).
pub fn build_playback_manifest(
    media_reader: &MediaReader,
    session_id: i64,
    after_seq: Option<u32>,
    max_segments: usize,
    max_bytes: usize,
) -> Result<PlaybackManifestDto, String> {
    let (storage_generation, db_path_opt, root_opt) = media_reader
        .binding_snapshot()
        .map_err(|e| e.to_string())?;
    let db_path = db_path_opt.ok_or_else(|| "índice SQLite indisponível".to_string())?;
    let root = root_opt.ok_or_else(|| "diretório de buffer indisponível".to_string())?;

    let index = StoreIndex::open_read_only(&db_path).map_err(|e| e.to_string())?;
    let session = index
        .get_session(session_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("sessão {session_id} não encontrada"))?;

    if session.root_path != root.dir_string() {
        return Err("sessão pertence a um buffer anterior".to_string());
    }

    let mut ready_segments = index
        .list_ready_segments_for_session(session_id)
        .map_err(|e| e.to_string())?;
    drop(index);

    let (mut init_file, init_len) = root
        .open_verified_read_handle(&session.init_path)
        .map_err(|_| "falha ao abrir init.mp4 da sessão".to_string())?;
    if init_len == 0 || init_len > izanagi_core::media::projection::MAX_INIT_SEGMENT_BYTES as u64 {
        return Err("tamanho inválido de init.mp4".to_string());
    }
    let mut init_bytes = vec![0u8; init_len as usize];
    init_file
        .read_exact(&mut init_bytes)
        .map_err(|_| "falha ao ler init.mp4 da sessão".to_string())?;
    let codecs = extract_init_codecs_info(&init_bytes)
        .map_err(|e| format!("falha ao extrair codecs do init.mp4: {e}"))?;

    ready_segments.sort_by_key(|s| (s.seq, s.segment_id));

    // Consolida `priming_do_run` por `run_no` a partir do primeiro segmento do run com
    // `audio_trim_json.mix.start_samples > 0`, sem sobrescrever com zeros posteriores.
    struct RunAcc {
        first_seq: u32,
        last_seq: u32,
        start_ms: u64,
        end_ms: u64,
        break_reason: String,
        metadata_version: i32,
        priming_samples: u32,
    }
    let mut runs_map: BTreeMap<u32, RunAcc> = BTreeMap::new();
    for seg in &ready_segments {
        let mix_trim = seg
            .audio_trim_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<AudioTrimMap>(raw).ok())
            .map(|trim| trim.mix);
        let mix_start_samples = mix_trim.map(|t| t.start_samples).unwrap_or(0);

        runs_map
            .entry(seg.run_no)
            .and_modify(|entry| {
                entry.last_seq = entry.last_seq.max(seg.seq);
                entry.start_ms = entry.start_ms.min(seg.start_ms);
                entry.end_ms = entry.end_ms.max(seg.end_ms);
                if entry.priming_samples == 0 && mix_start_samples > 0 {
                    entry.priming_samples = mix_start_samples;
                }
            })
            .or_insert(RunAcc {
                first_seq: seg.seq,
                last_seq: seg.seq,
                start_ms: seg.start_ms,
                end_ms: seg.end_ms,
                break_reason: seg.break_reason.clone(),
                metadata_version: seg.metadata_version,
                priming_samples: mix_start_samples,
            });
    }

    let runs: Vec<PlaybackRunInfoDto> = runs_map
        .into_iter()
        .map(|(run_no, acc)| PlaybackRunInfoDto {
            run_no,
            first_seq: acc.first_seq,
            last_seq: acc.last_seq,
            start_ms: acc.start_ms.to_string(),
            end_ms: acc.end_ms.to_string(),
            break_reason: acc.break_reason,
            metadata_version: acc.metadata_version,
            priming_samples: acc.priming_samples,
        })
        .collect();

    let eff_max_segments = max_segments.clamp(1, PLAYBACK_MANIFEST_MAX_SEGMENTS);
    let eff_max_bytes = max_bytes.clamp(1024, PLAYBACK_MANIFEST_MAX_BYTES);

    let mut manifest = PlaybackManifestDto {
        storage_generation: storage_generation.to_string(),
        session_id: session_id.to_string(),
        session_state: session.state.as_str().to_string(),
        config_hash: session.config_hash.clone(),
        width: codecs.width.max(session.width),
        height: codecs.height.max(session.height),
        video_codec: codecs.video_codec,
        audio_codec: codecs.audio_codec,
        video_init_url: format!("/v1/{storage_generation}/{session_id}/video/init.mp4"),
        audio_init_url: format!("/v1/{storage_generation}/{session_id}/audio/init.mp4"),
        runs,
        segments: Vec::new(),
        next_after_seq: None,
        has_more: false,
    };

    let base_bytes = serde_json::to_vec(&manifest)
        .map(|v| v.len())
        .unwrap_or(512);
    // Reserva pequena margem para `nextAfterSeq` e `hasMore: true`.
    let mut current_bytes = base_bytes + 32;

    let candidates: Vec<_> = ready_segments
        .into_iter()
        .filter(|s| after_seq.map_or(true, |cursor_seq| s.seq > cursor_seq))
        .collect();

    let total_candidates = candidates.len();
    for seg in candidates {
        if manifest.segments.len() >= eff_max_segments {
            manifest.has_more = true;
            break;
        }
        let mix_trim = seg
            .audio_trim_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<AudioTrimMap>(raw).ok())
            .map(|trim| trim.mix);
        let dto = PlaybackSegmentDto {
            segment_id: seg.segment_id.to_string(),
            seq: seg.seq,
            run_no: seg.run_no,
            break_reason: seg.break_reason,
            start_ms: seg.start_ms.to_string(),
            end_ms: seg.end_ms.to_string(),
            start_utc_ms: seg.start_utc_ms.to_string(),
            end_utc_ms: seg.end_utc_ms.to_string(),
            size_bytes: seg.size_bytes.to_string(),
            source_mask: seg.source_mask,
            audio_trim_start_samples: mix_trim.map(|t| t.start_samples).unwrap_or(0),
            audio_trim_end_samples: mix_trim.map(|t| t.end_samples).unwrap_or(0),
            metadata_version: seg.metadata_version,
            video_url: format!(
                "/v1/{storage_generation}/{session_id}/video/{}.m4s",
                seg.segment_id
            ),
            audio_url: format!(
                "/v1/{storage_generation}/{session_id}/audio/{}.m4s",
                seg.segment_id
            ),
        };
        let item_bytes = serde_json::to_vec(&dto).map(|v| v.len() + 1).unwrap_or(256);
        if !manifest.segments.is_empty() && current_bytes + item_bytes > eff_max_bytes {
            manifest.has_more = true;
            break;
        }
        current_bytes += item_bytes;
        manifest.segments.push(dto);
    }

    if manifest.segments.len() < total_candidates {
        manifest.has_more = true;
    }
    manifest.next_after_seq = if manifest.has_more {
        manifest.segments.last().map(|s| s.seq)
    } else {
        None
    };

    Ok(manifest)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportClipRequest {
    pub session_id: String,
    pub game_name: String,
    pub in_ms: String,
    pub out_ms: String,
    pub mode: String,
    pub local_path: Option<String>,
    pub strategy: Option<String>,
    pub request_key: Option<String>,
    /// Se `true`, apenas planeja (`planning` + pins) sem confirmar/executar ainda.
    pub plan_only: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportClipResponseDto {
    pub export_id: String,
    pub plan_id: String,
    pub request_key: String,
    pub state: String,
    pub actual_in_ms: String,
    pub actual_out_ms: String,
    pub compacted_pause_ms: String,
    pub run_count: usize,
    pub estimated_output_bytes: String,
    pub requires_multi_run_confirmation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOutputFileDto {
    pub path: String,
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportItemDto {
    pub export_id: String,
    pub request_key: String,
    pub session_id: Option<String>,
    pub game_name: String,
    pub in_ms: String,
    pub out_ms: String,
    pub actual_in_ms: Option<String>,
    pub actual_out_ms: Option<String>,
    pub mode: String,
    pub strategy: String,
    pub state: String,
    pub local_path: String,
    pub output_paths: Vec<String>,
    pub output_files: Vec<ExportOutputFileDto>,
    pub local_size_bytes: Option<String>,
    pub error_code: Option<String>,
    pub upload_state: String,
    pub created_utc_ms: String,
    pub updated_utc_ms: String,
}

impl From<ExportOutcomeRecord> for ExportItemDto {
    fn from(r: ExportOutcomeRecord) -> Self {
        let output_paths = r.resolved_output_paths();
        let output_files = output_paths
            .iter()
            .map(|p| ExportOutputFileDto {
                path: p.clone(),
                exists: std::path::Path::new(p).is_file(),
            })
            .collect();
        let is_split = r
            .export
            .plan_id
            .as_deref()
            .is_some_and(|p| p.starts_with("split-"))
            || output_paths.len() > 1;
        let strategy = if is_split {
            "split_by_run_no".to_string()
        } else {
            "compact".to_string()
        };
        Self {
            export_id: r.export.export_id.to_string(),
            request_key: r.export.request_key,
            session_id: r.export.session_id.map(|id| id.to_string()),
            game_name: r.export.game_name,
            in_ms: r.export.in_ms.to_string(),
            out_ms: r.export.out_ms.to_string(),
            actual_in_ms: r.actual_in_ms.map(|v| v.to_string()),
            actual_out_ms: r.actual_out_ms.map(|v| v.to_string()),
            mode: r.export.mode,
            strategy,
            state: r.export.state.as_str().to_string(),
            local_path: r.export.local_path,
            output_paths,
            output_files,
            local_size_bytes: r.local_size_bytes.map(|v| v.to_string()),
            error_code: r.error_code,
            upload_state: r.upload_state,
            created_utc_ms: r.created_utc_ms.to_string(),
            updated_utc_ms: r.updated_utc_ms.to_string(),
        }
    }
}

/// Resolve e valida a existência real em disco do arquivo alvo de `reveal_export`
/// para um `ExportOutcomeRecord` e índice de parte opcional (Spec §3.2 e §6.4).
pub fn resolve_reveal_export_target(
    outcome: &ExportOutcomeRecord,
    part_index: Option<usize>,
) -> Result<PathBuf, String> {
    if outcome.export.state != ExportDbState::LocalReady {
        return Err("exportação ainda não possui arquivo local pronto".to_string());
    }
    let resolved = outcome.resolved_output_paths();
    if resolved.is_empty() {
        return Err("nenhum arquivo de saída registrado para esta exportação".to_string());
    }
    if let Some(idx) = part_index {
        let Some(raw) = resolved.get(idx) else {
            return Err(format!(
                "parte #{idx} fora do intervalo ({} arquivo(s) registrado(s))",
                resolved.len()
            ));
        };
        let path = PathBuf::from(raw);
        if !path.is_file() {
            return Err(format!(
                "o arquivo da parte {} foi removido ou movido externamente do disco",
                idx + 1
            ));
        }
        return Ok(path);
    }

    resolved
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .ok_or_else(|| "arquivo exportado não foi encontrado em disco (removido externamente)".to_string())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelExportDto {
    pub export_id: String,
    pub deleted_planning_row: bool,
    pub tail_snapshot_removed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigStateDto {
    pub config: AppConfig,
    pub shortcuts: Vec<ShortcutBinding>,
    pub games: Vec<GameRecord>,
    pub managed_bytes: String,
    pub free_volume_bytes: String,
    pub autostart: Option<AutostartStatus>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigUpdatedDto {
    pub config: AppConfig,
    pub storage_generation: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartMicTestDto {
    pub test_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicLevelDto {
    pub test_id: String,
    pub dbfs: Option<f32>,
    pub peak_hold_dbfs: Option<f32>,
    pub normalized_level: f32,
    pub normalized_peak_hold: f32,
    pub band: &'static str,
    pub clipping: bool,
    pub readout: String,
    pub device_name: Option<String>,
    pub using_active_capture: bool,
    pub error: Option<String>,
}

fn sanitize_filename_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "IzanagiClip".to_string()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn vu_band_str(band: VuBand) -> &'static str {
    match band {
        VuBand::Silence => "silence",
        VuBand::Green => "green",
        VuBand::Yellow => "yellow",
        VuBand::Red => "red",
    }
}

// ---------------------------------------------------------------------------
// Comandos Tauri (Spec §3.2)
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn get_snapshot(window: WebviewWindow, state: State<'_, AppState>) -> Result<SnapshotDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let event_seq = state.event_sink.current_seq();
    let snap = state.handle.snapshot().map_err(|e| e.to_string())?;
    Ok(SnapshotDto::from_snapshot_with_seq(snap, event_seq))
}

#[tauri::command]
pub fn set_recording(
    window: WebviewWindow,
    state: State<'_, AppState>,
    active: bool,
) -> Result<RecordingStateDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    match state
        .handle
        .call(Command::SetRecordingActive { active }, CORE_CALL_TIMEOUT)
        .map_err(|e| e.to_string())?
    {
        CommandReply::RecordingToggled { recording_active } => {
            Ok(RecordingStateDto { recording_active })
        }
        _ => Err("resposta inesperada do núcleo em set_recording".to_string()),
    }
}

#[tauri::command]
pub fn save_last(
    window: WebviewWindow,
    state: State<'_, AppState>,
    seconds: u32,
    upload: Option<bool>,
) -> Result<SaveLastDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    match state
        .handle
        .call(
            Command::SaveLast {
                seconds,
                upload: upload.unwrap_or(false),
            },
            CORE_CALL_TIMEOUT,
        )
        .map_err(|e| e.to_string())?
    {
        CommandReply::SaveLastAccepted { seconds, upload } => Ok(SaveLastDto { seconds, upload }),
        _ => Err("resposta inesperada do núcleo em save_last".to_string()),
    }
}

#[tauri::command]
pub fn resolve_suggested_game(
    window: WebviewWindow,
    state: State<'_, AppState>,
    exe_key: String,
    display_name: String,
    action: SuggestedGameAction,
) -> Result<SnapshotDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    match state
        .handle
        .call(
            Command::ResolveSuggestedGame {
                exe_key,
                display_name,
                action,
            },
            CORE_CALL_TIMEOUT,
        )
        .map_err(|e| e.to_string())?
    {
        CommandReply::Snapshot(snap) => Ok(SnapshotDto::from_snapshot_with_seq(
            snap,
            state.event_sink.current_seq(),
        )),
        CommandReply::ConfigUpdated { .. } => {
            let snap = state.handle.snapshot().map_err(|e| e.to_string())?;
            Ok(SnapshotDto::from_snapshot_with_seq(
                snap,
                state.event_sink.current_seq(),
            ))
        }
        _ => Err("resposta inesperada do núcleo em resolve_suggested_game".to_string()),
    }
}

#[tauri::command]
pub async fn query_timeline(
    window: WebviewWindow,
    state: State<'_, AppState>,
    query: QueryTimelineRequest,
) -> Result<TimelinePageDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let from_utc_ms = parse_i64_str(&query.from_utc_ms, "fromUtcMs")?;
    let to_utc_ms = parse_i64_str(&query.to_utc_ms, "toUtcMs")?;
    let cursor = match query.cursor {
        Some(c) => Some(TimelineCursor {
            start_utc_ms: parse_i64_str(&c.start_utc_ms, "cursor.startUtcMs")?,
            segment_id: parse_i64_str(&c.segment_id, "cursor.segmentId")?,
        }),
        None => None,
    };
    let limit = query.limit.unwrap_or(200).clamp(1, 512);
    let media_reader = state.handle.media_reader();

    tokio::task::spawn_blocking(move || {
        let gen = media_reader.storage_generation();
        let page = media_reader
            .query_timeline(from_utc_ms, to_utc_ms, cursor, limit)
            .map_err(|e| e.to_string())?;
        Ok(timeline_page_to_dto(page, gen))
    })
    .await
    .map_err(|e| format!("falha interna ao consultar timeline: {e}"))?
}

#[tauri::command]
pub async fn list_thumbnails(
    window: WebviewWindow,
    state: State<'_, AppState>,
    query: ListThumbnailsRequest,
) -> Result<ThumbnailsPageDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let session_id = parse_i64_str(&query.session_id, "sessionId")?;
    let from_ms = parse_u64_str(&query.from_ms, "fromMs")?;
    let to_ms = parse_u64_str(&query.to_ms, "toMs")?;
    let cursor = match query.cursor {
        Some(c) => Some(ThumbnailCursor {
            timestamp_ms: parse_u64_str(&c.timestamp_ms, "cursor.timestampMs")?,
            thumbnail_id: parse_i64_str(&c.thumbnail_id, "cursor.thumbnailId")?,
        }),
        None => None,
    };
    let limit = query.limit.unwrap_or(128).clamp(1, 256);
    let media_reader = state.handle.media_reader();

    tokio::task::spawn_blocking(move || {
        let gen = media_reader.storage_generation();
        let (items, next_cursor, has_more) = media_reader
            .list_thumbnails(session_id, from_ms, to_ms, cursor, limit)
            .map_err(|e| e.to_string())?;
        Ok(ThumbnailsPageDto {
            storage_generation: gen.to_string(),
            items: items
                .into_iter()
                .map(|t| thumbnail_to_dto(t, gen))
                .collect(),
            next_cursor: next_cursor.map(|c| ThumbnailCursorOutDto {
                timestamp_ms: c.timestamp_ms.to_string(),
                thumbnail_id: c.thumbnail_id.to_string(),
            }),
            has_more,
        })
    })
    .await
    .map_err(|e| format!("falha interna ao listar miniaturas: {e}"))?
}

#[tauri::command]
pub async fn get_playback_manifest(
    window: WebviewWindow,
    state: State<'_, AppState>,
    query: PlaybackManifestRequest,
) -> Result<PlaybackManifestDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let session_id = parse_i64_str(&query.session_id, "sessionId")?;
    let after_seq = query.after_seq;
    let limit = query.limit.unwrap_or(PLAYBACK_MANIFEST_MAX_SEGMENTS);
    let media_reader = state.handle.media_reader();

    tokio::task::spawn_blocking(move || {
        build_playback_manifest(
            &media_reader,
            session_id,
            after_seq,
            limit,
            PLAYBACK_MANIFEST_MAX_BYTES,
        )
    })
    .await
    .map_err(|e| format!("falha interna ao montar manifesto de reprodução: {e}"))?
}

#[tauri::command]
pub async fn export_clip(
    window: WebviewWindow,
    state: State<'_, AppState>,
    request: ExportClipRequest,
) -> Result<ExportClipResponseDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let session_id = parse_i64_str(&request.session_id, "sessionId")?;
    let in_ms = parse_u64_str(&request.in_ms, "inMs")?;
    let out_ms = parse_u64_str(&request.out_ms, "outMs")?;
    let mode = ExportMode::from_str(&request.mode).map_err(|e| e.to_string())?;
    let strategy = match request.strategy.as_deref() {
        Some("split") | Some("split_by_run_no") => MultiRunStrategy::SplitByRunNo,
        _ => MultiRunStrategy::CompactWithElst,
    };

    let local_path = match request.local_path.filter(|p| !p.trim().is_empty()) {
        Some(p) => p,
        None => {
            let snap = state.handle.snapshot().map_err(|e| e.to_string())?;
            let safe_game = sanitize_filename_component(&request.game_name);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            snap.export_root
                .join(format!("{safe_game}_{ts}.mp4"))
                .to_string_lossy()
                .into_owned()
        }
    };

    let plan_only = request.plan_only.unwrap_or(false);
    let handle = state.handle.clone();
    let game_name = request.game_name;
    let request_key = request.request_key;

    tokio::task::spawn_blocking(move || {
        let planned = match handle
            .call(
                Command::PlanExport {
                    session_id,
                    game_name,
                    in_ms,
                    out_ms,
                    mode,
                    local_path,
                    strategy,
                    request_key,
                    ttl_ms: None,
                },
                EXPORT_PLAN_TIMEOUT,
            )
            .map_err(|e| e.to_string())?
        {
            CommandReply::ExportPlanned(summary) => summary,
            _ => return Err("resposta inesperada do núcleo em PlanExport".to_string()),
        };

        if plan_only {
            return Ok(ExportClipResponseDto {
                export_id: planned.export_id.to_string(),
                plan_id: planned.plan_id,
                request_key: planned.request_key,
                state: ExportDbState::Planning.as_str().to_string(),
                actual_in_ms: planned.actual_in_ms.to_string(),
                actual_out_ms: planned.actual_out_ms.to_string(),
                compacted_pause_ms: planned.compacted_pause_ms.to_string(),
                run_count: planned.run_count,
                estimated_output_bytes: planned.estimated_output_bytes.to_string(),
                requires_multi_run_confirmation: planned.requires_multi_run_confirmation,
            });
        }

        let confirmed_id = match handle
            .call(
                Command::ConfirmExportPlan {
                    plan_id: planned.plan_id.clone(),
                    request_key: planned.request_key.clone(),
                    upload: false,
                },
                CORE_CALL_TIMEOUT,
            )
            .map_err(|e| e.to_string())?
        {
            CommandReply::ExportPlanConfirmed { export_id, .. } => export_id,
            _ => return Err("resposta inesperada do núcleo em ConfirmExportPlan".to_string()),
        };

        // Dispara remux sem bloquear o comando da UI; fechamento de `main` não cancela jobs confirmados.
        let _ = handle.submit(Command::ExecuteExport {
            export_id: confirmed_id,
            strategy,
        });

        Ok(ExportClipResponseDto {
            export_id: confirmed_id.to_string(),
            plan_id: planned.plan_id,
            request_key: planned.request_key,
            state: ExportDbState::Queued.as_str().to_string(),
            actual_in_ms: planned.actual_in_ms.to_string(),
            actual_out_ms: planned.actual_out_ms.to_string(),
            compacted_pause_ms: planned.compacted_pause_ms.to_string(),
            run_count: planned.run_count,
            estimated_output_bytes: planned.estimated_output_bytes.to_string(),
            requires_multi_run_confirmation: planned.requires_multi_run_confirmation,
        })
    })
    .await
    .map_err(|e| format!("falha interna em export_clip: {e}"))?
}

#[tauri::command]
pub async fn list_exports(
    window: WebviewWindow,
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> Result<Vec<ExportItemDto>, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let lim = limit.unwrap_or(50).clamp(1, 200);
    let media_reader = state.handle.media_reader();

    tokio::task::spawn_blocking(move || {
        let items = media_reader
            .list_recent_exports(lim)
            .map_err(|e| e.to_string())?;
        Ok(items.into_iter().map(ExportItemDto::from).collect())
    })
    .await
    .map_err(|e| format!("falha interna ao listar exportações: {e}"))?
}

#[tauri::command]
pub fn cancel_export(
    window: WebviewWindow,
    state: State<'_, AppState>,
    export_id: String,
) -> Result<CancelExportDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let id = parse_i64_str(&export_id, "exportId")?;
    match state
        .handle
        .call(Command::CancelExport { export_id: id }, CORE_CALL_TIMEOUT)
        .map_err(|e| e.to_string())?
    {
        CommandReply::ExportCancelled {
            export_id,
            deleted_planning_row,
            tail_snapshot_removed,
        } => Ok(CancelExportDto {
            export_id: export_id.to_string(),
            deleted_planning_row,
            tail_snapshot_removed,
        }),
        _ => Err("resposta inesperada do núcleo em cancel_export".to_string()),
    }
}

#[tauri::command]
pub async fn reveal_export(
    window: WebviewWindow,
    state: State<'_, AppState>,
    export_id: String,
    part_index: Option<usize>,
) -> Result<(), String> {
    let _ = ensure_main_caller(&window, &state)?;
    let id = parse_i64_str(&export_id, "exportId")?;
    let media_reader = state.handle.media_reader();

    tokio::task::spawn_blocking(move || {
        let outcome = media_reader
            .get_export_outcome(id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "exportação não encontrada".to_string())?;
        let target_path = resolve_reveal_export_target(&outcome, part_index)?;
        reveal_file_in_explorer(&target_path)
    })
    .await
    .map_err(|e| format!("falha interna em reveal_export: {e}"))?
}

#[tauri::command]
pub fn get_config(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<ConfigStateDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let current_exe = std::env::current_exe().ok();
    let autostart = izanagi_core::query_autostart_status(current_exe.as_deref()).ok();
    match state
        .handle
        .call(Command::GetConfig, CORE_CALL_TIMEOUT)
        .map_err(|e| e.to_string())?
    {
        CommandReply::Config {
            config,
            shortcuts,
            games,
            managed_bytes,
            free_volume_bytes,
        } => Ok(ConfigStateDto {
            config,
            shortcuts,
            games,
            managed_bytes: managed_bytes.to_string(),
            free_volume_bytes: free_volume_bytes.to_string(),
            autostart,
        }),
        _ => Err("resposta inesperada do núcleo em get_config".to_string()),
    }
}

#[tauri::command]
pub fn set_config(
    window: WebviewWindow,
    state: State<'_, AppState>,
    expected_revision: String,
    patch: ConfigPatch,
) -> Result<ConfigUpdatedDto, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let rev = parse_u64_str(&expected_revision, "expectedRevision")?;
    match state
        .handle
        .call(
            Command::SetConfig {
                expected_revision: rev,
                patch,
            },
            CORE_CALL_TIMEOUT,
        )
        .map_err(|e| e.to_string())?
    {
        CommandReply::ConfigUpdated {
            config,
            storage_generation,
        } => Ok(ConfigUpdatedDto {
            config,
            storage_generation: storage_generation.to_string(),
        }),
        _ => Err("resposta inesperada do núcleo em set_config".to_string()),
    }
}

#[tauri::command]
pub async fn choose_folder(
    window: WebviewWindow,
    state: State<'_, AppState>,
    target: Option<String>,
    title: Option<String>,
    initial_dir: Option<String>,
) -> Result<Option<String>, String> {
    let generation = ensure_main_caller(&window, &state)?;
    if state
        .dialog_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("já existe um diálogo de seleção aberto".to_string());
    }

    let dialog_title = title.unwrap_or_else(|| match target.as_deref() {
        Some("buffer") | Some("buffer_root") => "Selecionar pasta do buffer do Izanagi".to_string(),
        Some("export") | Some("export_root") => "Selecionar pasta de exportação de clipes".to_string(),
        _ => "Selecionar pasta".to_string(),
    });
    let init_path = initial_dir.map(PathBuf::from);
    let in_flight = Arc::clone(&state.dialog_in_flight);
    let lifecycle = Arc::clone(&state.lifecycle);

    let result = tokio::task::spawn_blocking(move || {
        let res = pick_folder_sta(dialog_title, init_path);
        in_flight.store(false, Ordering::Release);
        res
    })
    .await
    .map_err(|e| format!("falha interna no seletor de pasta: {e}"))??;

    // Descarta resultado se `main` foi fechada/destruída enquanto o diálogo estava aberto.
    let still_valid = lifecycle
        .lock()
        .map(|sm| sm.is_generation_current(generation))
        .unwrap_or(false);
    if !still_valid {
        return Ok(None);
    }

    Ok(result.map(|p| p.to_string_lossy().into_owned()))
}

#[tauri::command]
pub async fn choose_game(
    window: WebviewWindow,
    state: State<'_, AppState>,
    title: Option<String>,
    initial_dir: Option<String>,
) -> Result<Vec<String>, String> {
    let generation = ensure_main_caller(&window, &state)?;
    if state
        .dialog_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err("já existe um diálogo de seleção aberto".to_string());
    }

    let dialog_title =
        title.unwrap_or_else(|| "Selecionar executável de jogo (*.exe)".to_string());
    let init_path = initial_dir.map(PathBuf::from);
    let in_flight = Arc::clone(&state.dialog_in_flight);
    let lifecycle = Arc::clone(&state.lifecycle);

    let result = tokio::task::spawn_blocking(move || {
        let res = pick_executables_sta(dialog_title, init_path);
        in_flight.store(false, Ordering::Release);
        res
    })
    .await
    .map_err(|e| format!("falha interna no seletor de jogos: {e}"))??;

    let still_valid = lifecycle
        .lock()
        .map(|sm| sm.is_generation_current(generation))
        .unwrap_or(false);
    if !still_valid {
        return Ok(Vec::new());
    }

    Ok(result
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect())
}

#[tauri::command]
pub async fn list_windows(
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<Vec<OpenWindowDto>, String> {
    let _ = ensure_main_caller(&window, &state)?;
    tokio::task::spawn_blocking(enumerate_open_windows)
        .await
        .map_err(|e| format!("falha ao enumerar janelas: {e}"))
}

/// Reinicia o `GlobalShortcutManager` e a thread de despacho com a lista validada de atalhos.
/// Retorna eventuais conflitos/falhas de registro no Windows para permitir rollback atômico.
pub fn install_global_shortcuts(
    app: &tauri::AppHandle,
    state: &AppState,
    bindings: Vec<ShortcutBinding>,
) -> Result<(), String> {
    // Derruba o gerenciador anterior antes de registrar novos atalhos globais no Windows.
    if let Ok(mut guard) = state.shortcuts_manager.lock() {
        guard.take();
    }

    match GlobalShortcutManager::start(bindings) {
        Ok(mgr) => {
            let mut conflicts = Vec::new();
            for outcome in mgr.registration_report() {
                match outcome {
                    izanagi_core::ShortcutRegistrationOutcome::Registered { .. } => {}
                    izanagi_core::ShortcutRegistrationOutcome::Conflict { binding, reason } => {
                        conflicts.push(format!("{} ({})", binding.label, reason));
                    }
                    izanagi_core::ShortcutRegistrationOutcome::Failed { binding, reason } => {
                        conflicts.push(format!("{} ({})", binding.label, reason));
                    }
                }
            }
            if !conflicts.is_empty() {
                drop(mgr);
                return Err(format!(
                    "Conflito ao registrar atalhos globais: {}",
                    conflicts.join("; ")
                ));
            }

            let rx = mgr.events().clone();
            if let Ok(mut guard) = state.shortcuts_manager.lock() {
                *guard = Some(mgr);
            }
            let app_for_keys = app.clone();
            let handle_for_keys = state.handle.clone();
            let _ = std::thread::Builder::new()
                .name("izanagi-hotkey-dispatch".to_string())
                .spawn(move || {
                    while let Ok(ev) = rx.recv() {
                        match ev.action {
                            izanagi_core::ShortcutAction::OpenUi => {
                                let st = app_for_keys.state::<AppState>();
                                open_or_focus_main(&app_for_keys, &st);
                            }
                            izanagi_core::ShortcutAction::ToggleRecording => {
                                let _ = handle_for_keys.submit(Command::ToggleRecording);
                            }
                            izanagi_core::ShortcutAction::SaveLast => {
                                let _ = handle_for_keys.submit(Command::SaveLast {
                                    seconds: crate::lifecycle::DEFAULT_SAVE_LAST_SECONDS,
                                    upload: false,
                                });
                            }
                        }
                    }
                });
            Ok(())
        }
        Err(izanagi_core::ShortcutError::UnsupportedPlatform) => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

#[tauri::command]
pub fn set_shortcuts(
    app: tauri::AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    bindings: Vec<ShortcutBinding>,
) -> Result<Vec<ShortcutBinding>, String> {
    let _ = ensure_main_caller(&window, &state)?;

    // Guarda bindings anteriores para restauração imediata caso o Windows reporte conflito.
    let previous_bindings = match state
        .handle
        .call(Command::GetConfig, CORE_CALL_TIMEOUT)
        .map_err(|e| e.to_string())?
    {
        CommandReply::Config { shortcuts, .. } => shortcuts,
        _ => Vec::new(),
    };

    let updated = match state
        .handle
        .call(Command::UpdateShortcuts { bindings }, CORE_CALL_TIMEOUT)
        .map_err(|e| e.to_string())?
    {
        CommandReply::ShortcutsUpdated { bindings } => bindings,
        _ => return Err("resposta inesperada do núcleo em set_shortcuts".to_string()),
    };

    if let Err(err) = install_global_shortcuts(&app, &state, updated.clone()) {
        if !previous_bindings.is_empty() {
            let _ = state.handle.call(
                Command::UpdateShortcuts {
                    bindings: previous_bindings.clone(),
                },
                CORE_CALL_TIMEOUT,
            );
            let _ = install_global_shortcuts(&app, &state, previous_bindings);
        }
        return Err(err);
    }

    Ok(updated)
}

#[tauri::command]
pub fn set_autostart(
    window: WebviewWindow,
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<AutostartStatus, String> {
    let _ = ensure_main_caller(&window, &state)?;
    let current_exe = std::env::current_exe().ok();
    match state
        .handle
        .call(
            Command::SetAutostart {
                enabled,
                current_exe,
            },
            CORE_CALL_TIMEOUT,
        )
        .map_err(|e| e.to_string())?
    {
        CommandReply::Autostart(status) => Ok(status),
        _ => Err("resposta inesperada do núcleo em set_autostart".to_string()),
    }
}

#[tauri::command]
pub fn start_mic_test(
    window: WebviewWindow,
    state: State<'_, AppState>,
    draft_gain: Option<f32>,
    draft_muted: Option<bool>,
    on_level: Channel<MicLevelDto>,
) -> Result<StartMicTestDto, String> {
    let generation = ensure_main_caller(&window, &state)?;
    let gain = draft_gain.unwrap_or(1.0);
    let muted = draft_muted.unwrap_or(false);
    let (test_id, stop_flag) = state.mic_test.start_new(generation);

    let telemetry = state.handle.active_mic_telemetry();
    let lifecycle = Arc::clone(&state.lifecycle);
    let mic_controller = Arc::clone(&state.mic_test);

    let spawn_res = std::thread::Builder::new()
        .name(format!("izanagi-mic-test-{test_id}"))
        .spawn(move || {
            let mut on_demand = OnDemandMicMeter::new();
            let mut vu = MicVuMeterState::new();
            let mut last_tick = Instant::now();
            let test_id_str = test_id.to_string();

            loop {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let gen_valid = lifecycle
                    .lock()
                    .map(|sm| sm.is_generation_current(generation))
                    .unwrap_or(false);
                if !gen_valid {
                    break;
                }

                let now = Instant::now();
                let dt_ms = now.saturating_duration_since(last_tick).as_millis() as u64;
                last_tick = now;

                let (raw_peak, device_name, using_active_capture, error) =
                    if let Some((peak, name)) = telemetry.read_snapshot() {
                        if on_demand.is_running() {
                            on_demand.stop();
                        }
                        (peak, name, true, None)
                    } else {
                        if !on_demand.is_running() {
                            on_demand.ensure_started();
                        }
                        let sample = on_demand.sample();
                        (sample.peak_linear, sample.device_name, false, sample.error)
                    };

                vu.update(raw_peak, gain, muted, dt_ms.max(1));

                let dto = MicLevelDto {
                    test_id: test_id_str.clone(),
                    dbfs: vu.current_dbfs.is_finite().then_some(vu.current_dbfs),
                    peak_hold_dbfs: vu.peak_hold_dbfs.is_finite().then_some(vu.peak_hold_dbfs),
                    normalized_level: vu.normalized_level(),
                    normalized_peak_hold: vu.normalized_peak_hold(),
                    band: vu_band_str(vu.band()),
                    clipping: vu.is_clipping(),
                    readout: vu.readout(),
                    device_name,
                    using_active_capture,
                    error,
                };

                if on_level.send(dto).is_err() {
                    break;
                }

                std::thread::sleep(MIC_TEST_INTERVAL);
            }

            on_demand.stop();
            let _ = mic_controller.stop(Some(test_id));
        });

    if let Err(err) = spawn_res {
        let _ = state.mic_test.stop(Some(test_id));
        return Err(format!("falha ao iniciar teste de microfone: {err}"));
    }

    Ok(StartMicTestDto {
        test_id: test_id.to_string(),
    })
}

#[tauri::command]
pub fn stop_mic_test(
    window: WebviewWindow,
    state: State<'_, AppState>,
    test_id: Option<String>,
) -> Result<bool, String> {
    if window.label() != MAIN_WINDOW_LABEL {
        return Err("comando permitido apenas para a janela principal".to_string());
    }
    let parsed_id = match test_id {
        Some(raw) if !raw.trim().is_empty() => Some(parse_u64_str(&raw, "testId")?),
        _ => None,
    };
    Ok(state.mic_test.stop(parsed_id))
}

#[tauri::command]
pub fn send_to_tray(
    app: tauri::AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
) -> Result<(), String> {
    if window.label() != MAIN_WINDOW_LABEL {
        return Err("comando permitido apenas para a janela principal".to_string());
    }
    request_send_to_tray(&app, &state);
    Ok(())
}
