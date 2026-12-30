pub mod commands;
pub mod events;
pub mod lifecycle;
pub mod media;
pub mod tray;
pub mod win32;

use crate::commands::{
    begin_voluntary_shutdown, handle_os_end_session_confirmed, install_global_shortcuts,
    open_or_focus_main, AppState, MicTestController,
};
use crate::events::TauriEventSink;
use crate::lifecycle::{should_open_main_from_second_instance, MainWindowStateMachine};
use crate::media::{MediaReadPool, MEDIA_SCHEME_NAME};
use crate::tray::build_tray;
use crate::win32::{
    show_daemon_lock_busy_dialog, SessionEndCallbacks, SessionShutdownMonitor,
};
use izanagi_core::{EngineOptions, IzanagiEngine, ShortcutBinding};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tauri::Manager;

/// Resultado da tentativa de abrir/travar `daemon.lock` exclusivo na inicialização.
enum LockAcquireError {
    Busy,
    Other(String),
}

fn resolve_izanagi_home_dir() -> Result<PathBuf, String> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        Ok(PathBuf::from(local).join("Izanagi"))
    } else {
        Ok(std::env::temp_dir().join("Izanagi"))
    }
}

/// Adquire `daemon.lock` exclusivo sem remover arquivo existente nem tocar `index.sqlite` se ocupado.
fn acquire_daemon_lock(home: &std::path::Path) -> Result<std::fs::File, LockAcquireError> {
    std::fs::create_dir_all(home)
        .map_err(|e| LockAcquireError::Other(format!("falha ao criar diretório home: {e}")))?;
    let lock_path = home.join("daemon.lock");

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(&lock_path)
        {
            Ok(f) => Ok(f),
            Err(err) => {
                // ERROR_SHARING_VIOLATION (32) ou ERROR_LOCK_VIOLATION (33)
                if matches!(err.raw_os_error(), Some(32) | Some(33))
                    || err.kind() == std::io::ErrorKind::PermissionDenied
                {
                    Err(LockAcquireError::Busy)
                } else {
                    Err(LockAcquireError::Other(format!(
                        "falha ao abrir daemon.lock: {err}"
                    )))
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| LockAcquireError::Other(format!("falha ao abrir daemon.lock: {e}")))
    }
}

/// Inicializa e executa a casca residente Tauri v2 (Lote 2).
pub fn run_app(start_in_tray: bool) -> Result<(), String> {
    izanagi_core::logging::init(false);

    let home = resolve_izanagi_home_dir()?;
    let daemon_lock = match acquire_daemon_lock(&home) {
        Ok(lock) => lock,
        Err(LockAcquireError::Busy) => {
            show_daemon_lock_busy_dialog();
            return Err("daemon.lock ocupado por outra instância (Izanagi v1 ou instância ativa)".to_string());
        }
        Err(LockAcquireError::Other(msg)) => return Err(msg),
    };

    let lifecycle = Arc::new(Mutex::new(MainWindowStateMachine::new()));
    let event_sink = Arc::new(TauriEventSink::new(Arc::clone(&lifecycle)));

    let mut engine_opts = EngineOptions::default();
    engine_opts.home_dir = Some(home.clone());
    engine_opts.config_path = Some(home.join("config.json"));
    engine_opts.enable_native_capture = true;

    let engine = IzanagiEngine::start(engine_opts, Arc::clone(&event_sink) as Arc<dyn izanagi_core::EventSink>)
        .map_err(|e| format!("falha ao iniciar IzanagiEngine: {e}"))?;
    let handle = engine.handle();
    let media_pool = MediaReadPool::start(handle.media_reader())?;
    let media_pool_for_protocol = Arc::clone(&media_pool);

    let app_state = AppState {
        handle: handle.clone(),
        engine: Arc::new(Mutex::new(Some(engine))),
        media_pool,
        event_sink: Arc::clone(&event_sink),
        lifecycle: Arc::clone(&lifecycle),
        mic_test: Arc::new(MicTestController::new()),
        dialog_in_flight: Arc::new(AtomicBool::new(false)),
        shortcuts_manager: Arc::new(Mutex::new(None)),
        daemon_lock: Arc::new(Mutex::new(Some(daemon_lock))),
        session_monitor: Arc::new(Mutex::new(None)),
    };

    let app = tauri::Builder::default()
        // Plugin single-instance registrado PRIMEIRO (Spec §3.1).
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if should_open_main_from_second_instance(&argv) {
                let state = app.state::<AppState>();
                open_or_focus_main(app, &state);
            }
        }))
        .register_asynchronous_uri_scheme_protocol(MEDIA_SCHEME_NAME, move |ctx, request, responder| {
            media_pool_for_protocol.handle_tauri_protocol(
                ctx.webview_label(),
                request,
                responder,
            );
        })
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            commands::get_snapshot,
            commands::set_recording,
            commands::save_last,
            commands::resolve_suggested_game,
            commands::query_timeline,
            commands::list_thumbnails,
            commands::get_playback_manifest,
            commands::export_clip,
            commands::list_exports,
            commands::cancel_export,
            commands::reveal_export,
            commands::get_config,
            commands::set_config,
            commands::choose_folder,
            commands::choose_game,
            commands::list_windows,
            commands::set_shortcuts,
            commands::set_autostart,
            commands::start_mic_test,
            commands::stop_mic_test,
            commands::send_to_tray,
        ])
        .setup(move |app| {
            let app_handle = app.handle().clone();
            let state = app.state::<AppState>();
            state.event_sink.bind_app(app_handle.clone());

            // Bandeja nativa Windows (TrayIconBuilder).
            let _tray = build_tray(app)?;

            // Janela top-level oculta dedicada a WM_QUERYENDSESSION / WM_ENDSESSION.
            let app_for_end = app_handle.clone();
            let lifecycle_for_query = Arc::clone(&state.lifecycle);
            if let Ok(monitor) = SessionShutdownMonitor::start(SessionEndCallbacks {
                on_query_end_session: Box::new(move || {
                    if let Ok(mut sm) = lifecycle_for_query.lock() {
                        sm.prepare_for_os_session_end();
                    }
                    izanagi_core::logging::log("WM_QUERYENDSESSION recebido: preparação reversível concluída");
                }),
                on_end_session_cancelled: Box::new(|| {
                    izanagi_core::logging::log("WM_ENDSESSION cancelado pelo sistema: operação retomada");
                }),
                on_end_session_confirmed: Box::new(move || {
                    let st = app_for_end.state::<AppState>();
                    handle_os_end_session_confirmed(&app_for_end, &st);
                }),
            }) {
                if let Ok(mut guard) = state.session_monitor.lock() {
                    *guard = Some(monitor);
                }
            }

            // Atalhos globais Win32 (RegisterHotKey) em thread dedicada.
            let initial_bindings = ShortcutBinding::default_mvp_bindings();
            if let Err(err) = install_global_shortcuts(&app_handle, &state, initial_bindings) {
                izanagi_core::logging::log(format!("Aviso ao registrar atalhos globais iniciais: {err}"));
            }

            // Abre `main` somente quando não iniciado com `--tray`.
            if !start_in_tray {
                open_or_focus_main(&app_handle, &state);
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .map_err(|e| format!("falha ao construir aplicação Tauri: {e}"))?;

    app.run(|app_handle, event| {
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            let state = app_handle.state::<AppState>();
            if !state.allow_exit() {
                api.prevent_exit();
                if state.is_shutting_down() {
                    begin_voluntary_shutdown(app_handle, &state);
                }
            }
        }
    });

    Ok(())
}
