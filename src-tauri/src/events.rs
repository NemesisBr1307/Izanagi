use crate::lifecycle::{MainWindowStateMachine, MAIN_WINDOW_LABEL};
use izanagi_core::{CoreEvent, EventSink, PublishResult};
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::Emitter;

pub const EVENT_CAPTURE_CHANGED: &str = "capture-changed";
pub const EVENT_SEGMENT_SEALED: &str = "segment-sealed";
pub const EVENT_STORAGE_CHANGED: &str = "storage-changed";
pub const EVENT_EXPORT_PROGRESS: &str = "export-progress";
pub const EVENT_EXPORT_FINISHED: &str = "export-finished";
pub const EVENT_CONFIG_CHANGED: &str = "config-changed";
pub const EVENT_DIAGNOSTIC: &str = "diagnostic";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CaptureChangedPayload {
    seq: String,
    recording_active: Option<bool>,
    session_id: Option<String>,
    session_state: Option<String>,
    active_game_name: Option<String>,
    run_no: Option<u32>,
    storage_generation: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SegmentSealedPayload {
    seq: String,
    session_id: String,
    segment_id: String,
    segment_seq: u32,
    run_no: u32,
    start_ms: String,
    end_ms: String,
    thumbnails_written: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StorageChangedPayload {
    seq: String,
    storage_generation: String,
    buffer_root: String,
    free_volume_bytes: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportUpdatedPayload {
    seq: String,
    export_id: String,
    state: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ConfigChangedPayload {
    seq: String,
    revision: String,
    storage_generation: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticPayload {
    seq: String,
    message: String,
}

/// Adaptador `EventSink` que traduz `CoreEvent` em eventos Tauri direcionados exclusivamente
/// à janela `main`, com números de sequência monotônicos e IDs/timestamps de 64 bits em string decimal.
pub struct TauriEventSink {
    app: Arc<Mutex<Option<tauri::AppHandle>>>,
    lifecycle: Arc<Mutex<MainWindowStateMachine>>,
    seq: AtomicU64,
}

impl TauriEventSink {
    pub fn new(lifecycle: Arc<Mutex<MainWindowStateMachine>>) -> Self {
        Self {
            app: Arc::new(Mutex::new(None)),
            lifecycle,
            seq: AtomicU64::new(1),
        }
    }

    pub fn bind_app(&self, app: tauri::AppHandle) {
        if let Ok(mut guard) = self.app.lock() {
            *guard = Some(app);
        }
    }

    pub fn unbind_app(&self) {
        if let Ok(mut guard) = self.app.lock() {
            guard.take();
        }
    }

    fn next_seq(&self) -> String {
        self.seq.fetch_add(1, Ordering::Relaxed).to_string()
    }

    /// Retorna o último número de sequência já emitido (0 se nenhum evento foi emitido ainda).
    pub fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire).saturating_sub(1)
    }
}

impl EventSink for TauriEventSink {
    fn try_publish(&self, event: CoreEvent) -> PublishResult {
        // Não emite quando `main` está ausente/destruindo ou durante encerramento.
        let main_open = self
            .lifecycle
            .lock()
            .ok()
            .and_then(|sm| sm.active_generation())
            .is_some();
        if !main_open {
            return PublishResult::Dropped;
        }

        let app_opt = self.app.lock().ok().and_then(|g| g.clone());
        let Some(app) = app_opt else {
            return PublishResult::Closed;
        };

        let seq = self.next_seq();
        let emit_res = match event {
            CoreEvent::StatusChanged {
                recording_active,
                session_state,
                active_game_name,
                storage_generation,
            } => app.emit_to(
                MAIN_WINDOW_LABEL,
                EVENT_CAPTURE_CHANGED,
                CaptureChangedPayload {
                    seq,
                    recording_active: Some(recording_active),
                    session_id: None,
                    session_state,
                    active_game_name,
                    run_no: None,
                    storage_generation: Some(storage_generation.to_string()),
                },
            ),
            CoreEvent::SessionStateChanged {
                session_id,
                state,
                run_no,
            } => app.emit_to(
                MAIN_WINDOW_LABEL,
                EVENT_CAPTURE_CHANGED,
                CaptureChangedPayload {
                    seq,
                    recording_active: None,
                    session_id: Some(session_id.to_string()),
                    session_state: Some(state),
                    active_game_name: None,
                    run_no: Some(run_no),
                    storage_generation: None,
                },
            ),
            CoreEvent::SegmentPublished {
                session_id,
                segment_id,
                seq: segment_seq,
                run_no,
                start_ms,
                end_ms,
                thumbnails_written,
            } => app.emit_to(
                MAIN_WINDOW_LABEL,
                EVENT_SEGMENT_SEALED,
                SegmentSealedPayload {
                    seq,
                    session_id: session_id.to_string(),
                    segment_id: segment_id.to_string(),
                    segment_seq,
                    run_no,
                    start_ms: start_ms.to_string(),
                    end_ms: end_ms.to_string(),
                    thumbnails_written,
                },
            ),
            CoreEvent::StorageChanged {
                storage_generation,
                buffer_root,
                free_volume_bytes,
            } => app.emit_to(
                MAIN_WINDOW_LABEL,
                EVENT_STORAGE_CHANGED,
                StorageChangedPayload {
                    seq,
                    storage_generation: storage_generation.to_string(),
                    buffer_root: buffer_root.to_string_lossy().into_owned(),
                    free_volume_bytes: free_volume_bytes.to_string(),
                },
            ),
            CoreEvent::ExportUpdated { export_id, state } => {
                let is_terminal =
                    matches!(state.as_str(), "local_ready" | "failed" | "cancelled");
                let event_name = if is_terminal {
                    EVENT_EXPORT_FINISHED
                } else {
                    EVENT_EXPORT_PROGRESS
                };
                app.emit_to(
                    MAIN_WINDOW_LABEL,
                    event_name,
                    ExportUpdatedPayload {
                        seq,
                        export_id: export_id.to_string(),
                        state,
                    },
                )
            }
            CoreEvent::ConfigUpdated {
                revision,
                storage_generation,
            } => app.emit_to(
                MAIN_WINDOW_LABEL,
                EVENT_CONFIG_CHANGED,
                ConfigChangedPayload {
                    seq,
                    revision: revision.to_string(),
                    storage_generation: storage_generation.to_string(),
                },
            ),
            CoreEvent::Diagnostic { message } => app.emit_to(
                MAIN_WINDOW_LABEL,
                EVENT_DIAGNOSTIC,
                DiagnosticPayload { seq, message },
            ),
            CoreEvent::EngineStopped { .. } => return PublishResult::Closed,
        };

        match emit_res {
            Ok(()) => PublishResult::Published,
            Err(_) => PublishResult::Dropped,
        }
    }
}
