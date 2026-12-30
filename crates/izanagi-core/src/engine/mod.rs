pub mod actor;
pub mod clock;
pub mod config;
pub mod export_ops;
pub mod facade;
#[cfg(windows)]
pub mod foreground;
#[cfg(windows)]
pub mod recording;
#[cfg(windows)]
pub mod runtime;

use std::time::{Duration, Instant};

pub use actor::{
    ActiveSession, ActorEffect, BreakReason, CandidateTarget, CaptureReadiness, DaemonActor,
    DaemonEvent, DaemonState, MediaFaultKind, PauseReason, PausedSession, SessionEndReason,
};
pub use clock::{
    detect_utc_jump_ms, hns_to_audio_48khz, hns_to_ms_floor, hns_to_video_90khz,
    qpc_ticks_to_100ns, relative_100ns_from_qpc, Clock, ClockError, FakeClock, SessionClock,
    SystemClock, TimestampCheck, AUDIO_TIMESCALE_HZ, DEFAULT_FAKE_QPC_FREQUENCY, HNS_PER_MS,
    HNS_PER_SECOND, UTC_JUMP_THRESHOLD_MS, VIDEO_TIMESCALE_HZ,
};
pub use config::{
    AppConfig, AudioMixConfig, ConfigError, ConfigPatch, StorageEstimate, DEFAULT_AAC_BITRATE_BPS,
    DEFAULT_AAC_STREAM_COUNT, DEFAULT_ESTIMATED_JPEG_BYTES, DEFAULT_FPS, DEFAULT_MAX_BUFFER_BYTES,
    DEFAULT_MAX_HEIGHT, DEFAULT_MAX_WIDTH, DEFAULT_MIN_FREE_RESERVE_BYTES,
    DEFAULT_PAUSE_RESOURCE_RELEASE_MS, DEFAULT_RECONCILE_INTERVAL_MS, DEFAULT_RETENTION_SECS,
    DEFAULT_STABILITY_MS, DEFAULT_THUMBNAIL_INTERVAL_SECS, DEFAULT_VIDEO_BITRATE_BPS, GB_DECIMAL,
};
pub use export_ops::{
    apply_suggested_game_action, cancel_export_job, check_buffer_root_swap_blockers,
    execute_queued_export_job, filter_candidate_segments_for_plan,
    finalize_save_last_with_open_tail, segments_to_remux_sources,
    select_ready_segment_ids_for_save_last, OptionalService, PlannedExportSummary,
    SessionMediaLayoutInfo, SessionSegmentMedia, SuggestedGameAction, SuggestedGameInfo,
    ThumbnailDescriptor, PLAN_EXPORT_POSTROLL_MS, PLAN_EXPORT_PREROLL_MS,
};
pub use facade::{
    Command, CommandReply, CoreError, CoreEvent, CoreHandle, EngineOptions, EventSink,
    IzanagiEngine, MediaReader, NoopEventSink, PublishResult, ReplyReceiver, ShutdownReport,
    Snapshot, COMMAND_QUEUE_CAPACITY, EVENT_DISPATCH_QUEUE_CAPACITY,
};

/// Duração mínima de captura saudável contínua para limpar automaticamente um `capture_diagnostic`
/// transitório anterior (por exemplo, `atraso de áudio > 2 s` após recuperação automática).
pub const DEFAULT_DIAGNOSTIC_CLEAR_AFTER: Duration = Duration::from_secs(5);

/// Controla a limpeza automática de diagnósticos transitórios de captura assim que o pipeline
/// volta a gravar sem falhas por um período contínuo (`>= 5 s`).
#[derive(Debug, Clone)]
pub struct CaptureDiagnosticAutoClear {
    clear_after: Duration,
    healthy_since: Option<Instant>,
}

impl CaptureDiagnosticAutoClear {
    pub fn new(clear_after: Duration) -> Self {
        Self {
            clear_after,
            healthy_since: None,
        }
    }

    pub fn observe_healthy_tick(
        &mut self,
        has_diagnostic: bool,
        capture_active: bool,
        now: Instant,
    ) -> bool {
        if !has_diagnostic || !capture_active {
            self.healthy_since = None;
            return false;
        }
        let since = *self.healthy_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= self.clear_after {
            self.healthy_since = None;
            return true;
        }
        false
    }

    pub fn reset(&mut self) {
        self.healthy_since = None;
    }
}

impl Default for CaptureDiagnosticAutoClear {
    fn default() -> Self {
        Self::new(DEFAULT_DIAGNOSTIC_CLEAR_AFTER)
    }
}
