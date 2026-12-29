pub mod actor;
pub mod clock;
pub mod config;
#[cfg(windows)]
mod foreground;
#[cfg(windows)]
mod recording;
#[cfg(windows)]
mod runtime;
pub mod shortcuts;
pub mod tray;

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
pub use shortcuts::{
    GlobalShortcutManager, ShortcutAction, ShortcutBinding, ShortcutError, ShortcutEvent,
    ShortcutModifiers, ShortcutRegistrationOutcome,
};
pub use tray::{
    build_izanagi_tray_icon, OpenUiDebouncer, SystemTrayHost, TrayAction, TrayError, TrayState,
    DEFAULT_OPEN_UI_DEBOUNCE, DEFAULT_TRAY_SAVE_LAST_SECONDS,
};

use crate::ipc::pipe::{
    allow_set_foreground_for_pid, default_pipe_name, spawn_ui_process_isolated, NamedPipeServer,
    NamedPipeServerConfig, UiSpawnArgs, MIN_PIPE_INSTANCES,
};
use crate::ipc::protocol::IpcRouter;
use crate::store::index::StoreIndex;
#[cfg(windows)]
use crate::store::retention::{OsVolumeSpaceProvider, VolumeSpaceProvider};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Janela mínima entre spawns consecutivos do processo `--ui` para evitar corridas por clique rápido.
pub const DEFAULT_UI_SPAWN_COOLDOWN: Duration = Duration::from_millis(750);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiSpawnDecision {
    SpawnNew,
    ReuseExisting,
    SkipDebounced,
}

/// Guarda de spawn único da janela `--ui`: impede abrir uma segunda instância enquanto
/// um processo filho já estiver vivo ou dentro da janela curta de debounce.
#[derive(Debug, Clone)]
pub struct UiSpawnGuard {
    cooldown: Duration,
    last_spawn: Option<Instant>,
}

impl UiSpawnGuard {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_spawn: None,
        }
    }

    pub fn decide(&mut self, child_alive: bool, now: Instant) -> UiSpawnDecision {
        if child_alive {
            return UiSpawnDecision::ReuseExisting;
        }
        if let Some(prev) = self.last_spawn {
            if now.saturating_duration_since(prev) < self.cooldown {
                return UiSpawnDecision::SkipDebounced;
            }
        }
        self.last_spawn = Some(now);
        UiSpawnDecision::SpawnNew
    }

    pub fn mark_exited(&mut self) {
        self.last_spawn = None;
    }
}

impl Default for UiSpawnGuard {
    fn default() -> Self {
        Self::new(DEFAULT_UI_SPAWN_COOLDOWN)
    }
}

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

#[derive(Debug, Clone)]
pub struct DaemonRunConfig {
    pub pipe_name: String,
    pub auth_token: String,
    pub pipe_instances: u32,
    pub db_path: Option<PathBuf>,
    pub save_last_seconds: u32,
    pub enable_tray: bool,
    pub enable_shortcuts: bool,
    pub bind_ui_pid: bool,
}

impl DaemonRunConfig {
    pub fn default_with_token(auth_token: String) -> Self {
        Self {
            pipe_name: default_pipe_name(),
            auth_token,
            pipe_instances: MIN_PIPE_INSTANCES.max(4),
            db_path: None,
            save_last_seconds: DEFAULT_TRAY_SAVE_LAST_SECONDS,
            enable_tray: true,
            enable_shortcuts: true,
            bind_ui_pid: true,
        }
    }
}

/// Ciclo residente do processo `--daemon`: sobe servidor Named Pipe overlapped (`>= 2` instâncias),
/// ícone na bandeja Win32 com guarda `allow_exit`, thread dedicada de atalhos globais (`MOD_NOREPEAT`)
/// e spawn isolado do processo `--ui` via `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`.
#[cfg(not(windows))]
pub fn run_daemon(_: DaemonRunConfig) -> Result<(), String> {
    Err("Windows necessário".into())
}
#[cfg(windows)]
pub fn run_daemon(config: DaemonRunConfig) -> Result<(), String> {
    let runtime::Boot {
        config: app,
        home,
        db,
        root,
        file,
        index,
        lock: _lock,
    } = runtime::boot(&config).map_err(|e| e.to_string())?;
    let store = Some(index);
    let tray_state = TrayState::new(config.save_last_seconds);
    let allow_exit = tray_state.allow_exit_flag();
    let router = Arc::new(IpcRouter::with_system_clock(
        config.auth_token.clone(),
        store,
        allow_exit,
    ));

    router.set_managed_root(Some(root.clone()));
    router.set_app_config(app.clone());
    router.configure_runtime_storage(file, home, db.clone(), config.db_path.clone(), config.bind_ui_pid);
    if let Ok(free) = OsVolumeSpaceProvider.query_free_bytes(root.dir()) {
        router.set_free_volume_bytes(free);
    }
    router.set_recording_active(app.auto_record_on_start);
    tray_state.set_recording(app.auto_record_on_start);
    let caps = crate::capture::probe_capabilities();
    let mode = crate::audio::resolve_audio_capture_mode(&caps);
    router.set_wgc_yellow_border_mandatory(caps.wgc_yellow_border_mandatory);
    match caps.process_audio_loopback {
        crate::capture::CapabilityProbeStatus::Reduced { reason }
        | crate::capture::CapabilityProbeStatus::Unavailable { reason } => {
            router.set_process_loopback_status(true, Some(reason));
        }
        crate::capture::CapabilityProbeStatus::Available => {
            router.set_process_loopback_status(false, None);
        }
    }

    let pipe_cfg = NamedPipeServerConfig::new(
        config.pipe_name.clone(),
        config.pipe_instances.max(MIN_PIPE_INSTANCES),
    )
    .map_err(|e| e.to_string())?;
    let server = NamedPipeServer::start(pipe_cfg, Arc::clone(&router))
        .map_err(|e| format!("falha ao iniciar Named Pipe IPC: {e}"))?;

    let tray_host = if config.enable_tray {
        Some(
            SystemTrayHost::create(tray_state.clone())
                .map_err(|e| format!("falha ao criar bandeja Win32: {e}"))?,
        )
    } else {
        None
    };

    let shortcuts = if config.enable_shortcuts {
        match GlobalShortcutManager::start(ShortcutBinding::default_mvp_bindings()) {
            Ok(mgr) => Some(mgr),
            Err(err) => {
                crate::logging::log(format!("Aviso: atalhos globais indisponíveis: {err}"));
                None
            }
        }
    } else {
        None
    };

    crate::logging::log(format!(
        "Pipe ativo. Bandeja={} ícone 32x32. Atalhos={}",
        tray_host.is_some(),
        shortcuts.is_some()
    ));
    let _hook = foreground::Hook::install();
    let capture_index = StoreIndex::open(&db).map_err(|e| e.to_string())?;
    let export_index = StoreIndex::open(&db).map_err(|e| e.to_string())?;
    let capture = {
        let router = router.clone();
        let root = root.clone();
        std::thread::spawn(move || {
            runtime::record(capture_index, root, router, app, mode).map_err(|e| e.to_string())
        })
    };
    let exports = {
        let router = router.clone();
        std::thread::spawn(move || runtime::exports(export_index, root, router))
    };
    let mut observed_ui_requests = 0;
    let mut active_ui_child: Option<crate::ipc::pipe::SpawnedUiProcess> = None;
    let mut ui_spawn_guard = UiSpawnGuard::default();
    let mut focus_pending = false;

    let spawn_ui =
        |active_child: &mut Option<crate::ipc::pipe::SpawnedUiProcess>,
         guard: &mut UiSpawnGuard| {
            let child_alive = if let Some(child) = active_child.as_ref() {
                match child.wait(Duration::ZERO) {
                    Ok(true) => {
                        crate::logging::log(format!(
                            "UI pid={} encerrada antes de novo pedido, código={:?}",
                            child.pid(),
                            child.exit_code()
                        ));
                        *active_child = None;
                        guard.mark_exited();
                        false
                    }
                    Ok(false) | Err(_) => true,
                }
            } else {
                false
            };

            match guard.decide(child_alive, Instant::now()) {
                UiSpawnDecision::ReuseExisting => {
                    if let Some(child) = active_child.as_ref() {
                        let _ = allow_set_foreground_for_pid(child.pid());
                        crate::logging::log(format!("Reutilizando UI pid={}", child.pid()));
                    }
                    return;
                }
                UiSpawnDecision::SkipDebounced => {
                    crate::logging::log("Pedido duplicado de abrir UI ignorado (debounce)");
                    return;
                }
                UiSpawnDecision::SpawnNew => {}
            }

            if let Ok(exe) = std::env::current_exe() {
                let spawn_args = UiSpawnArgs {
                    executable: exe,
                    pipe_name: config.pipe_name.clone(),
                    auth_token: config.auth_token.clone(),
                    daemon_pid: router.daemon_pid(),
                    extra_args: Vec::new(),
                };
                match spawn_ui_process_isolated(&spawn_args) {
                    Ok(child) => {
                        router.bind_ui(child.pid());
                        crate::logging::log(format!("UI iniciada pid={}", child.pid()));
                        let _ = allow_set_foreground_for_pid(child.pid());
                        *active_child = Some(child);
                    }
                    Err(err) => {
                        guard.mark_exited();
                        crate::logging::log(format!(
                            "Falha ao iniciar processo --ui isolado: {err}"
                        ));
                    }
                }
            }
        };

    let request_ui = || {
        if let Err(err) = router.request_ui() {
            crate::logging::log(format!("Erro ao solicitar interface: {err}"));
        }
    };
    while !tray_state.can_terminate_daemon() {
        pump_win32_messages();
        if capture.is_finished() || exports.is_finished() {
            break;
        }
        if let Some(host) = &tray_host {
            let armed = router.recording_requested();
            if armed != tray_state.is_recording() {
                tray_state.set_recording(armed);
                host.sync_menu_labels();
            }
        }

        if let Some(host) = &tray_host {
            for action in host.poll_actions() {
                match action {
                    TrayAction::OpenUi => {
                        crate::logging::log("Bandeja: abrir");
                        request_ui();
                    }
                    TrayAction::ToggleRecording => {
                        router.set_recording_active(tray_state.is_recording());
                    }
                    TrayAction::SaveLast(secs) => {
                        router.record_save_last_local(secs);
                    }
                    TrayAction::Exit => {}
                }
            }
        }

        if let Some(mgr) = &shortcuts {
            for ev in mgr.poll_events() {
                match ev.action {
                    ShortcutAction::OpenUi => request_ui(),
                    ShortcutAction::ToggleRecording => {
                        let active = router.toggle_recording_local();
                        tray_state.set_recording(active);
                        if let Some(host) = &tray_host {
                            host.sync_menu_labels();
                        }
                    }
                    ShortcutAction::SaveLast => {
                        router.record_save_last_local(tray_state.save_last_seconds());
                    }
                }
            }
        }

        let current_ui_requests = router.ui_open_requests();
        if current_ui_requests > observed_ui_requests {
            observed_ui_requests = current_ui_requests;
            focus_pending = true;
            spawn_ui(&mut active_ui_child, &mut ui_spawn_guard);
        }
        if let Some(child) = active_ui_child.as_ref() {
            if matches!(child.wait(Duration::ZERO), Ok(true)) {
                crate::logging::log(format!(
                    "UI pid={} encerrada, código={:?}",
                    child.pid(),
                    child.exit_code()
                ));
                active_ui_child = None;
                ui_spawn_guard.mark_exited();
                focus_pending = false;
            } else if focus_pending && foreground::signal_ui(child.pid(), false) {
                focus_pending = false;
                router.confirm_ui_visible(observed_ui_requests);
            }
        }

        std::thread::sleep(Duration::from_millis(25));
    }

    if let Some(mgr) = shortcuts {
        mgr.shutdown();
    }
    router
        .allow_exit_flag()
        .store(true, std::sync::atomic::Ordering::Release);
    router.stop_export();
    if let Some(child) = active_ui_child {
        if matches!(child.wait(Duration::ZERO), Ok(false)) {
            foreground::signal_ui(child.pid(), true);
            let _ = child.wait(Duration::from_secs(3));
        }
    }
    server.shutdown();
    let result = capture.join();
    exports
        .join()
        .map_err(|_| "worker de exportação interrompido")?;
    result.map_err(|_| "worker de gravação interrompido")?
}

#[cfg(windows)]
fn pump_win32_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    let mut msg = MSG::default();
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(not(windows))]
fn pump_win32_messages() {}
