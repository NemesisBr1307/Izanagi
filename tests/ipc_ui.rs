use eframe::egui_wgpu::WgpuSetup;
use eframe::wgpu::{Backends, PowerPreference};
use izanagi::daemon::actor::BreakReason;
use izanagi::daemon::clock::FakeClock;
use izanagi::daemon::shortcuts::{
    GlobalShortcutManager, ShortcutAction, ShortcutBinding, ShortcutModifiers,
};
use izanagi::daemon::tray::{build_izanagi_tray_icon, TrayAction, TrayState};
use izanagi::ipc::pipe::{
    allow_set_foreground_for_pid, NamedPipeClient, NamedPipeServer, NamedPipeServerConfig,
    PipeError, MIN_PIPE_INSTANCES,
};
use izanagi::ipc::protocol::{
    IpcCommand, IpcErrorCode, IpcResponsePayload, IpcRouter, OptionalService,
};
use izanagi::media::AudioTrimMap;
use izanagi::store::index::{
    ExportMode, NewSessionParams, PrepareSegmentParams, ReserveSegmentParams, StoreIndex,
};
use izanagi::ui::{build_ui_wgpu_configuration, UiCloseDisposition, UiLifecycleState};
use izanagi::{generate_request_key_hex, generate_uuid_v4, PROTOCOL_VERSION};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

fn unique_test_pipe_name(tag: &str) -> String {
    let suffix = generate_uuid_v4().expect("UUID v4 via BCryptGenRandom");
    format!(r"\\.\pipe\izanagi-b4-{tag}-{suffix}")
}

fn seed_store_with_ready_segment() -> (StoreIndex, i64, i64) {
    let mut store = StoreIndex::open_in_memory().expect("abrir SQLite em memória");
    let game = store
        .upsert_game("valorant.exe", "VALORANT")
        .expect("registrar jogo");
    let session = store
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: r"C:\IzanagiTest\buffer".to_string(),
            init_path: "sessions/1/init.mp4".to_string(),
            init_bytes: 1024,
            started_utc_ms: 1_700_000_000_000,
            qpc_origin: 0,
            qpc_frequency: 10_000_000,
            width: 1920,
            height: 1080,
            config_hash: "cfg-b4".to_string(),
        })
        .expect("criar sessão");

    let seg_id = store
        .reserve_segment_writing(&ReserveSegmentParams {
            session_id: session.session_id,
            seq: 1,
            run_no: 1,
            break_reason: BreakReason::Initial,
            provisional_start_ms: 0,
            provisional_end_ms: 5_000,
            provisional_start_utc_ms: 1_700_000_000_000,
            provisional_end_utc_ms: 1_700_000_005_000,
            rel_path: "sessions/1/seg_000001.m4s".to_string(),
            source_mask: 0b0111,
        })
        .expect("reservar segmento");

    store
        .prepare_segment(&PrepareSegmentParams {
            segment_id: seg_id,
            start_ms: 0,
            end_ms: 5_000,
            start_utc_ms: 1_700_000_000_000,
            end_utc_ms: 1_700_000_005_000,
            size_bytes: 4096,
            checksum: "a".repeat(64),
            source_mask: 0b0111,
            audio_trims: AudioTrimMap::default(),
        })
        .expect("preparar segmento");

    store
        .commit_segment_ready(seg_id, &[], &[])
        .expect("promover segmento para ready");

    (store, session.session_id, seg_id)
}

#[test]
fn named_pipe_overlapped_handshake_auth_and_multi_instance() {
    let pipe_name = unique_test_pipe_name("auth");
    let token = generate_request_key_hex().expect("gerar token IPC");
    let allow_exit = Arc::new(AtomicBool::new(false));
    let router = Arc::new(IpcRouter::with_system_clock(
        token.clone(),
        None,
        Arc::clone(&allow_exit),
    ));

    // Config com menos de 2 instâncias deve ser rejeitada explicitamente.
    assert!(NamedPipeServerConfig::new(pipe_name.clone(), MIN_PIPE_INSTANCES - 1).is_err());

    let cfg = NamedPipeServerConfig::new(pipe_name.clone(), 3).expect("config válida");
    let server = NamedPipeServer::start(cfg, Arc::clone(&router)).expect("subir servidor pipe");
    assert!(server.instance_count() >= MIN_PIPE_INSTANCES);
    assert!(
        server.user_sid().starts_with("S-1-"),
        "DACL do pipe deve usar o SID do usuário atual, obtido: {}",
        server.user_sid()
    );

    // 1) Cliente sem handshake Hello deve receber Unauthorized.
    let mut unauth = NamedPipeClient::connect(&pipe_name, Duration::from_secs(2))
        .expect("conectar cliente não autenticado");
    let resp = unauth
        .send_command(IpcCommand::Ping)
        .expect("resposta para Ping sem Hello");
    assert_eq!(resp.error_code(), Some(IpcErrorCode::Unauthorized));

    // 2) Versão de protocolo incompatível -> ProtocolMismatch.
    let resp = unauth
        .send_command(IpcCommand::Hello {
            protocol_version: PROTOCOL_VERSION + 99,
            auth_token: token.clone(),
        })
        .expect("resposta para Hello incompatível");
    assert_eq!(resp.error_code(), Some(IpcErrorCode::ProtocolMismatch));

    // 3) Token inválido -> Unauthorized.
    let resp = unauth
        .send_command(IpcCommand::Hello {
            protocol_version: PROTOCOL_VERSION,
            auth_token: "token-errado".to_string(),
        })
        .expect("resposta para Hello inválido");
    assert_eq!(resp.error_code(), Some(IpcErrorCode::Unauthorized));
    drop(unauth);

    // 4) Duas instâncias simultâneas autenticadas no mesmo Named Pipe overlapped.
    let mut client_a =
        NamedPipeClient::connect_and_authenticate(&pipe_name, &token, Duration::from_secs(2))
            .expect("autenticar cliente A");
    let mut client_b =
        NamedPipeClient::connect_and_authenticate(&pipe_name, &token, Duration::from_secs(2))
            .expect("autenticar cliente B simultaneamente");

    assert_eq!(client_a.daemon_pid(), Some(std::process::id()));
    assert_eq!(client_b.daemon_pid(), Some(std::process::id()));

    let pong_a = client_a
        .send_command(IpcCommand::Ping)
        .expect("Ping no cliente A");
    assert_eq!(
        pong_a.payload,
        IpcResponsePayload::Pong {
            protocol_version: PROTOCOL_VERSION
        }
    );

    // Verifica que o Hello retorna o PID verificado pelo kernel (GetNamedPipeClientProcessId).
    let hello_again = client_b
        .send_command(IpcCommand::Hello {
            protocol_version: PROTOCOL_VERSION,
            auth_token: token.clone(),
        })
        .expect("re-handshake no cliente B");
    assert_eq!(
        hello_again.payload,
        IpcResponsePayload::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            daemon_pid: std::process::id(),
            client_pid: std::process::id(),
        }
    );

    drop(client_a);
    drop(client_b);
    server.shutdown();
}

#[test]
fn optional_discord_and_drive_commands_return_deterministic_unsupported_without_features() {
    let pipe_name = unique_test_pipe_name("features");
    let token = generate_request_key_hex().expect("gerar token IPC");
    let allow_exit = Arc::new(AtomicBool::new(false));
    let router = Arc::new(IpcRouter::with_system_clock(
        token.clone(),
        None,
        Arc::clone(&allow_exit),
    ));
    let server = NamedPipeServer::start(
        NamedPipeServerConfig::new(pipe_name.clone(), 2).expect("config"),
        Arc::clone(&router),
    )
    .expect("subir servidor");

    let mut client =
        NamedPipeClient::connect_and_authenticate(&pipe_name, &token, Duration::from_secs(2))
            .expect("autenticar cliente");

    if !cfg!(feature = "discord-rpc") {
        let discord_cmds = vec![
            IpcCommand::Voice {
                action: "join".to_string(),
            },
            IpcCommand::Connect {
                service: OptionalService::Discord,
            },
            IpcCommand::Disconnect {
                service: OptionalService::Discord,
            },
        ];
        for cmd in discord_cmds {
            let resp = client.send_command(cmd).expect("enviar comando Discord");
            match resp.payload {
                IpcResponsePayload::Error(err) => {
                    assert_eq!(err.code, IpcErrorCode::Unsupported);
                    assert_eq!(err.feature.as_deref(), Some("discord-rpc"));
                }
                other => panic!("esperado Unsupported para discord-rpc, obtido: {other:?}"),
            }
        }
    }

    if !cfg!(feature = "drive") {
        let drive_cmds = vec![
            IpcCommand::Connect {
                service: OptionalService::GoogleDrive,
            },
            IpcCommand::Disconnect {
                service: OptionalService::GoogleDrive,
            },
            IpcCommand::RetryUpload { export_id: 42 },
            IpcCommand::SaveLast {
                seconds: 30,
                upload: true,
            },
            IpcCommand::ConfirmExportPlan {
                plan_id: "plan-1".to_string(),
                request_key: "req-1".to_string(),
                upload: true,
            },
        ];
        for cmd in drive_cmds {
            let resp = client.send_command(cmd).expect("enviar comando Drive");
            match resp.payload {
                IpcResponsePayload::Error(err) => {
                    assert_eq!(err.code, IpcErrorCode::Unsupported);
                    assert_eq!(err.feature.as_deref(), Some("drive"));
                }
                other => panic!("esperado Unsupported para drive, obtido: {other:?}"),
            }
        }
    }

    // SaveLast local (upload=false) continua funcionando normalmente no MVP sem drive.
    let local_save = client
        .send_command(IpcCommand::SaveLast {
            seconds: 30,
            upload: false,
        })
        .expect("SaveLast local");
    assert_eq!(
        local_save.payload,
        IpcResponsePayload::SaveLastAccepted {
            seconds: 30,
            upload: false
        }
    );

    drop(client);
    server.shutdown();
}

#[test]
fn open_ui_enforces_allow_set_foreground_window_handoff() {
    let pipe_name = unique_test_pipe_name("openui");
    let token = generate_request_key_hex().expect("gerar token IPC");
    let allow_exit = Arc::new(AtomicBool::new(false));
    let router = Arc::new(IpcRouter::with_system_clock(
        token.clone(),
        None,
        Arc::clone(&allow_exit),
    ));
    let server = NamedPipeServer::start(
        NamedPipeServerConfig::new(pipe_name.clone(), 2).expect("config"),
        Arc::clone(&router),
    )
    .expect("subir servidor");

    let mut client =
        NamedPipeClient::connect_and_authenticate(&pipe_name, &token, Duration::from_secs(2))
            .expect("autenticar cliente");

    // Sem AllowSetForegroundWindow prévio -> erro determinístico ForegroundHandoffRequired.
    let denied = client
        .send_command(IpcCommand::OpenUi {
            foreground_allowed: false,
        })
        .expect("OpenUi sem handoff");
    assert_eq!(
        denied.error_code(),
        Some(IpcErrorCode::ForegroundHandoffRequired)
    );
    assert_eq!(router.ui_open_requests(), 0);

    // Com AllowSetForegroundWindow prévio -> aceito e incrementa contador.
    let accepted = client
        .send_command(IpcCommand::OpenUi {
            foreground_allowed: true,
        })
        .expect("OpenUi com handoff");
    assert_eq!(
        accepted.payload,
        IpcResponsePayload::UiOpenAccepted {
            daemon_pid: std::process::id(),
            request_count: 1,
        }
    );
    assert_eq!(router.ui_open_requests(), 1);

    // Validação do helper Win32 real: rejeita PID 0 e executa AllowSetForegroundWindow(daemon_pid).
    assert!(matches!(
        allow_set_foreground_for_pid(0),
        Err(PipeError::InvalidConfig(_))
    ));
    let handoff_resp = client
        .open_ui_with_foreground_handoff(std::process::id())
        .expect("round-trip open_ui_with_foreground_handoff");
    match handoff_resp.payload {
        IpcResponsePayload::UiOpenAccepted { request_count, .. } => {
            assert_eq!(request_count, 2);
        }
        IpcResponsePayload::Error(err) => {
            // Em sessões headless/serviço (Session 0), o Win32 pode negar AllowSetForegroundWindow
            // se o processo de teste não possuir foco; nesse caso o daemon recusa com ForegroundHandoffRequired.
            assert_eq!(err.code, IpcErrorCode::ForegroundHandoffRequired);
        }
        other => panic!("resposta inesperada em open_ui_with_foreground_handoff: {other:?}"),
    }

    drop(client);
    server.shutdown();
}

#[test]
fn ui_lifecycle_minimize_suspends_repaints_and_wm_close_drains_release_plan_without_stopping_daemon(
) {
    let pipe_name = unique_test_pipe_name("lifecycle");
    let token = generate_request_key_hex().expect("gerar token IPC");
    let clock = Arc::new(FakeClock::new_10mhz(1_700_000_000_000));
    let (store, session_id, seg_id) = seed_store_with_ready_segment();
    let tray_state = TrayState::new(30);
    let router = Arc::new(IpcRouter::new(
        token.clone(),
        Some(store),
        clock,
        tray_state.allow_exit_flag(),
    ));

    let server = NamedPipeServer::start(
        NamedPipeServerConfig::new(pipe_name.clone(), 2).expect("config"),
        Arc::clone(&router),
    )
    .expect("subir servidor");

    let mut client =
        NamedPipeClient::connect_and_authenticate(&pipe_name, &token, Duration::from_secs(2))
            .expect("autenticar cliente");

    let local_clip_path = r"C:\IzanagiTest\exports\valorant_clip_01.mp4".to_string();
    let created = client
        .send_command(IpcCommand::CreateExportPlan {
            session_id,
            game_name: "VALORANT".to_string(),
            in_ms: 0,
            out_ms: 5_000,
            mode: ExportMode::Mixed,
            local_path: local_clip_path.clone(),
            segment_ids: vec![seg_id],
            ttl_ms: Some(60_000),
        })
        .expect("criar plano planning via IPC");

    let export_id = match created.payload {
        IpcResponsePayload::ExportPlanCreated { export_id, .. } => export_id,
        other => panic!("esperado ExportPlanCreated, obtido: {other:?}"),
    };

    // Verifica que o pin existe no SQLite enquanto o plano está vivo.
    router
        .with_store(|index, plans| {
            assert_eq!(plans.active_plan_count(), 1);
            assert!(index.get_export(export_id).unwrap().is_some());
            assert_eq!(index.list_active_pins().unwrap(), vec![(export_id, seg_id)]);
        })
        .expect("consultar store");

    let mut ui_state = UiLifecycleState::new();
    ui_state.track_plan(export_id);

    // 1) WM_SIZE / SIZE_MINIMIZED (Win+D / Alt+Tab / minimizar): mantém `--ui` vivo e suspende repaints.
    ui_state.on_minimized_changed(true);
    assert!(ui_state.is_minimized());
    assert!(ui_state.are_repaints_suspended());
    assert!(!ui_state.is_ui_exit_allowed());
    assert!(!ui_state.has_released_plans());

    // Plano e pin continuam intactos durante minimização.
    router
        .with_store(|index, _| {
            assert!(index.get_export(export_id).unwrap().is_some());
            assert_eq!(index.list_active_pins().unwrap(), vec![(export_id, seg_id)]);
        })
        .expect("verificar pin durante minimização");

    // Restaurar retoma repaints.
    ui_state.on_minimized_changed(false);
    assert!(!ui_state.is_minimized());
    assert!(!ui_state.are_repaints_suspended());

    // 2) WM_CLOSE / "Enviar à bandeja": intercepta, drena ReleasePlan no IPC e fecha SOMENTE `--ui`.
    let disposition = ui_state.on_close_or_send_to_tray(|tracked| {
        let mut released = 0usize;
        for &id in tracked {
            let resp = client
                .send_command(IpcCommand::ReleasePlan { export_id: id })
                .expect("enviar ReleasePlan");
            if matches!(
                resp.payload,
                IpcResponsePayload::PlanReleased { deleted: true, .. }
            ) {
                released += 1;
            }
        }
        released
    });

    assert_eq!(
        disposition,
        UiCloseDisposition::CancelCloseAndDrainPlans { released_plans: 1 }
    );
    assert!(ui_state.has_released_plans());
    assert!(ui_state.is_ui_exit_allowed());
    assert_eq!(
        ui_state.complete_ui_only_close(),
        UiCloseDisposition::CloseUiProcessOnly
    );

    // Plano `planning` não confirmado foi REMOVIDO (DELETE) e pins cascateados.
    router
        .with_store(|index, plans| {
            assert_eq!(plans.active_plan_count(), 0);
            assert!(index.get_export(export_id).unwrap().is_none());
            assert!(index.list_active_pins().unwrap().is_empty());
        })
        .expect("verificar DELETE após ReleasePlan");

    // Como o plano foi deletado (e não deixado em `cancelled`), o mesmo `local_path` pode ser reutilizado.
    let reused = client
        .send_command(IpcCommand::CreateExportPlan {
            session_id,
            game_name: "VALORANT".to_string(),
            in_ms: 0,
            out_ms: 5_000,
            mode: ExportMode::Mixed,
            local_path: local_clip_path,
            segment_ids: vec![seg_id],
            ttl_ms: Some(60_000),
        })
        .expect("reutilizar UNIQUE(local_path) após ReleasePlan");
    assert!(matches!(
        reused.payload,
        IpcResponsePayload::ExportPlanCreated { .. }
    ));

    // Fechar `--ui` NÃO encerra o `--daemon`: `allow_exit` permanece `false`.
    assert!(!tray_state.can_terminate_daemon());
    let blocked_shutdown = client
        .send_command(IpcCommand::ShutdownDaemon { allow_exit: false })
        .expect("ShutdownDaemon com allow_exit=false");
    assert_eq!(
        blocked_shutdown.error_code(),
        Some(IpcErrorCode::InvalidState)
    );
    assert!(!tray_state.can_terminate_daemon());

    // Desconexão abrupta do cliente também aciona DELETE dos planos `planning` não confirmados.
    drop(client);
    std::thread::sleep(Duration::from_millis(120));
    router
        .with_store(|index, plans| {
            assert_eq!(plans.active_plan_count(), 0);
            assert!(index.list_active_pins().unwrap().is_empty());
        })
        .expect("verificar DELETE na desconexão abrupta");

    // Somente com `allow_exit = true` (menu Sair da bandeja ou comando explícito) o daemon encerra.
    let mut admin =
        NamedPipeClient::connect_and_authenticate(&pipe_name, &token, Duration::from_secs(2))
            .expect("reconectar para encerramento explícito");
    let ok_shutdown = admin
        .send_command(IpcCommand::ShutdownDaemon { allow_exit: true })
        .expect("ShutdownDaemon com allow_exit=true");
    assert_eq!(ok_shutdown.payload, IpcResponsePayload::ShutdownAccepted);
    assert!(tray_state.can_terminate_daemon());

    drop(admin);
    server.shutdown();
}

#[test]
fn tray_allow_exit_wgpu_dx12_low_power_and_handle_list_isolation() {
    // 1) Bandeja: flag atômica allow_exit + ícone 32x32 RGBA sem tauri::*.
    let tray = TrayState::new(45);
    assert!(!tray.is_exit_allowed());
    assert!(!tray.can_terminate_daemon());
    assert_eq!(tray.toggle_recording_label(), "Iniciar gravação");
    assert_eq!(tray.save_last_label(), "Salvar últimos 45 segundos");

    tray.apply_action(TrayAction::ToggleRecording);
    assert!(tray.is_recording());
    assert_eq!(tray.toggle_recording_label(), "Pausar gravação");
    assert!(!tray.can_terminate_daemon());

    tray.apply_action(TrayAction::OpenUi);
    tray.apply_action(TrayAction::SaveLast(45));
    assert!(!tray.can_terminate_daemon());

    tray.apply_action(TrayAction::Exit);
    assert!(tray.is_exit_allowed());
    assert!(tray.can_terminate_daemon());

    let _icon = build_izanagi_tray_icon().expect("construir ícone RGBA 32x32 da bandeja");

    // 2) UI wgpu travada em Backends::DX12 + PowerPreference::LowPower.
    #[cfg(windows)]
    assert!(
        eframe::wgpu::Instance::enabled_backend_features().contains(Backends::DX12),
        "Selecionar DX12 na configuração requer compilar o backend dx12 do wgpu"
    );
    let native = izanagi::ui::build_ui_native_options();
    assert!(native.centered);
    assert_eq!(native.viewport.visible, Some(true));
    assert!(native
        .viewport
        .inner_size
        .is_some_and(|size| size.x > 0.0 && size.y > 0.0));
    let wgpu_cfg = build_ui_wgpu_configuration();
    match wgpu_cfg.wgpu_setup {
        WgpuSetup::CreateNew(setup) => {
            assert_eq!(setup.instance_descriptor.backends, Backends::DX12);
            assert_eq!(setup.power_preference, PowerPreference::LowPower);
        }
        WgpuSetup::Existing(_) => panic!("UI deve criar setup wgpu próprio DX12 + LowPower"),
    }

    // 3) Isolamento Win32 de handles via PROC_THREAD_ATTRIBUTE_HANDLE_LIST.
    #[cfg(windows)]
    {
        use izanagi::ipc::pipe::HandleListAttributeGuard;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{
            CloseHandle, SetHandleInformation, HANDLE_FLAGS, HANDLE_FLAG_INHERIT,
        };
        use windows::Win32::System::Threading::CreateEventW;

        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .expect("criar evento Win32 para teste de PROC_THREAD_ATTRIBUTE_HANDLE_LIST");
        unsafe {
            SetHandleInformation(event, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
                .expect("marcar evento herdável");
        }

        let guard = HandleListAttributeGuard::new(vec![event])
            .expect("inicializar e preencher PROC_THREAD_ATTRIBUTE_HANDLE_LIST");
        assert_eq!(guard.handle_count(), 1);
        assert!(!guard.as_raw().0.is_null());
        drop(guard);

        unsafe {
            let _ = SetHandleInformation(event, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
            let _ = CloseHandle(event);
        }
    }
}

#[test]
fn global_shortcuts_dedicated_thread_mod_norepeat_conflict_and_cleanup() {
    let chord_a = ShortcutBinding {
        id: 101,
        action: ShortcutAction::SaveLast,
        modifiers: ShortcutModifiers::ctrl_shift_alt(),
        vk: 0x86, // VK_F23 (evita colisão com atalhos comuns de desktop)
        label: "Ctrl+Shift+Alt+F23".to_string(),
    };
    let duplicate_chord = ShortcutBinding {
        id: 102,
        action: ShortcutAction::ToggleRecording,
        modifiers: ShortcutModifiers::ctrl_shift_alt(),
        vk: 0x86, // mesma combinação -> deve reportar Conflict
        label: "Ctrl+Shift+Alt+F23 (duplicado)".to_string(),
    };

    let mgr1 = GlobalShortcutManager::start(vec![chord_a.clone(), duplicate_chord])
        .expect("iniciar thread dedicada de atalhos globais");
    let report1 = mgr1.registration_report();
    assert_eq!(report1.len(), 2);
    assert!(
        report1[1].is_conflict(),
        "duplicata deve retornar Conflict determinístico: {:?}",
        report1[1]
    );

    let first_registered = report1[0].is_registered();
    if first_registered {
        // Segunda instância competindo pelo mesmo atalho global Win32 também deve acusar Conflict.
        let mgr2 = GlobalShortcutManager::start(vec![chord_a.clone()])
            .expect("iniciar segundo gerenciador para testar conflito Win32");
        assert!(
            mgr2.registration_report()[0].is_conflict(),
            "RegisterHotKey concorrente deve reportar Conflict: {:?}",
            mgr2.registration_report()[0]
        );
        mgr2.shutdown();
    }

    // Encerramento limpo envia WM_QUIT e executa UnregisterHotKey.
    mgr1.shutdown();

    if first_registered {
        // Após UnregisterHotKey no shutdown de mgr1, o mesmo atalho volta a ficar livre.
        let mgr3 = GlobalShortcutManager::start(vec![chord_a])
            .expect("re-registrar atalho após UnregisterHotKey");
        assert!(
            mgr3.registration_report()[0].is_registered(),
            "atalho deve ser liberado no shutdown: {:?}",
            mgr3.registration_report()[0]
        );
        mgr3.shutdown();
    }
}
