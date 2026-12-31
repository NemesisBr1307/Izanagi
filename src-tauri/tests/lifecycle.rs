use izanagi_core::engine::actor::BreakReason;
use izanagi_core::engine::config::AppConfig;
use izanagi_core::media::{
    build_fragment_m4s, build_init_segment, build_synthetic_fragment_tracks, AudioTrimMap,
    FragmentMetadataInput, InitSegmentConfig,
};
use izanagi_core::store::index::{
    ExportDbState, ExportMode, NewSessionParams, PrepareSegmentParams, ReserveSegmentParams,
    StoreIndex,
};
use izanagi_core::store::{FakeVolumeSpaceProvider, ManagedBufferRoot};
use izanagi_core::{
    Command, CommandReply, CoreError, EngineOptions, IzanagiEngine, NoopEventSink,
    COMMAND_QUEUE_CAPACITY,
};
use izanagi_app_lib::lifecycle::{
    parse_pre_tauri_args, run_shutdown_with_watchdog, should_open_main_from_second_instance,
    CloseDecision, CreationCompleteDecision, DestroyedDecision, ExitDecision, MainWindowState,
    MainWindowStateMachine, NativeCloseDecision, OpenDecision, PreTauriCliAction,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

static LIFECYCLE_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_dir(tag: &str) -> PathBuf {
    let id = LIFECYCLE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "izanagi-lote2-life-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("criar dir temporário");
    dir
}

#[test]
fn main_window_state_machine_enforces_transitions_creating_discard_and_reopen_coalescing() {
    let mut sm = MainWindowStateMachine::new();
    assert_eq!(sm.state(), MainWindowState::Ausente);

    // 1) Ausente -> Criando -> Aberta -> Destruindo -> Ausente.
    assert_eq!(sm.request_open(), OpenDecision::CreateWindow { generation: 1 });
    assert_eq!(sm.request_open(), OpenDecision::AlreadyCreating { generation: 1 });
    assert_eq!(
        sm.on_creation_complete(1),
        CreationCompleteDecision::ShowAndFocus { generation: 1 }
    );
    assert_eq!(sm.active_generation(), Some(1));
    assert_eq!(sm.request_open(), OpenDecision::FocusExisting { generation: 1 });

    // CloseRequested nativo transita Aberta -> Destruindo; múltiplos opens coalescem em no máx 1 reabertura.
    assert_eq!(
        sm.on_native_close_requested(),
        NativeCloseDecision::TransitionedToDestroying { generation: 1 }
    );
    assert_eq!(sm.active_generation(), None);
    assert_eq!(sm.request_open(), OpenDecision::QueuedReopen { generation: 1 });
    assert_eq!(sm.request_open(), OpenDecision::QueuedReopen { generation: 1 });

    // Destroyed transita para Ausente e dispara exatamente 1 reabertura.
    assert_eq!(
        sm.on_destroyed(Some(1)),
        DestroyedDecision::TransitionedToAbsent {
            invalidated_generation: 1,
            should_reopen: true,
            ready_to_shutdown_engine: false,
        }
    );
    assert_eq!(sm.state(), MainWindowState::Ausente);

    // 2) Criando + send_to_tray descarta silenciosamente sem jamais exibir a janela.
    assert_eq!(sm.request_open(), OpenDecision::CreateWindow { generation: 2 });
    assert_eq!(
        sm.request_send_to_tray(),
        CloseDecision::MarkDiscardCreating { generation: 2 }
    );
    assert_eq!(
        sm.on_creation_complete(2),
        CreationCompleteDecision::DestroySilently { generation: 2 }
    );
    assert_eq!(
        sm.on_destroyed(Some(2)),
        DestroyedDecision::TransitionedToAbsent {
            invalidated_generation: 2,
            should_reopen: false,
            ready_to_shutdown_engine: false,
        }
    );

    // 3) Criando + Sair descarta silenciosamente, cancela reabertura e só libera engine.shutdown() após Destroyed.
    assert_eq!(sm.request_open(), OpenDecision::CreateWindow { generation: 3 });
    assert_eq!(
        sm.request_exit(),
        ExitDecision::WaitForDestroyThenShutdown {
            generation: 3,
            dispatch_destroy_async: false,
        }
    );
    assert_eq!(sm.request_open(), OpenDecision::IgnoredShuttingDown);
    assert_eq!(
        sm.on_creation_complete(3),
        CreationCompleteDecision::DestroySilently { generation: 3 }
    );
    assert_eq!(
        sm.on_destroyed(Some(3)),
        DestroyedDecision::TransitionedToAbsent {
            invalidated_generation: 3,
            should_reopen: false,
            ready_to_shutdown_engine: true,
        }
    );
}

#[test]
fn pre_tauri_cli_and_single_instance_tray_rules() {
    assert_eq!(
        parse_pre_tauri_args(&["--probe".to_string()]),
        PreTauriCliAction::Probe
    );
    assert_eq!(
        parse_pre_tauri_args(&["--capabilities".to_string()]),
        PreTauriCliAction::Capabilities
    );
    assert_eq!(
        parse_pre_tauri_args(&["--version".to_string()]),
        PreTauriCliAction::Version
    );
    assert_eq!(
        parse_pre_tauri_args(&["-h".to_string()]),
        PreTauriCliAction::Help
    );
    assert_eq!(
        parse_pre_tauri_args(&["--tray".to_string()]),
        PreTauriCliAction::RunApp {
            start_in_tray: true
        }
    );
    assert_eq!(
        parse_pre_tauri_args(&[]),
        PreTauriCliAction::RunApp {
            start_in_tray: false
        }
    );

    // Segunda instância com `--tray` não abre `main`; execução normal abre/foca `main`.
    assert!(!should_open_main_from_second_instance(&[
        "izanagi.exe".to_string(),
        "--tray".to_string(),
    ]));
    assert!(should_open_main_from_second_instance(&[
        "izanagi.exe".to_string(),
    ]));
}

#[test]
fn shutdown_order_waits_for_destroyed_and_independent_watchdog_enforces_timeout() {
    // 1) Ordem estrita: `Sair` com `main` aberta aguarda `Destroyed` antes de desligar o motor.
    let mut sm = MainWindowStateMachine::new();
    assert_eq!(sm.request_open(), OpenDecision::CreateWindow { generation: 1 });
    assert_eq!(
        sm.on_creation_complete(1),
        CreationCompleteDecision::ShowAndFocus { generation: 1 }
    );
    assert_eq!(
        sm.request_exit(),
        ExitDecision::WaitForDestroyThenShutdown {
            generation: 1,
            dispatch_destroy_async: true,
        }
    );
    // Ainda em Destruindo -> engine NÃO pode ser encerrado ainda.
    assert!(matches!(sm.state(), MainWindowState::Destruindo { .. }));
    assert_eq!(sm.request_exit(), ExitDecision::AlreadyShuttingDown);

    // Quando `Destroyed` chega, libera o shutdown do motor exatamente uma vez.
    assert_eq!(
        sm.on_destroyed(Some(1)),
        DestroyedDecision::TransitionedToAbsent {
            invalidated_generation: 1,
            should_reopen: false,
            ready_to_shutdown_engine: true,
        }
    );

    // 2) Shutdown voluntário concluindo dentro do prazo retorna código 0.
    let (tx_ok, rx_ok) = mpsc::sync_channel(1);
    run_shutdown_with_watchdog(
        Duration::from_secs(2),
        || {
            std::thread::sleep(Duration::from_millis(20));
        },
        move |code| {
            let _ = tx_ok.send(code);
        },
    );
    assert_eq!(rx_ok.recv_timeout(Duration::from_secs(2)).unwrap(), 0);

    // 3) Worker travado estoura o temporizador independente e retorna código 1 sem travar o processo.
    let unblock = Arc::new((Mutex::new(false), Condvar::new()));
    let unblock_worker = Arc::clone(&unblock);
    let (tx_to, rx_to) = mpsc::sync_channel(1);
    let started = Instant::now();
    run_shutdown_with_watchdog(
        Duration::from_millis(120),
        move || {
            let (lock, cvar) = &*unblock_worker;
            let done = lock.lock().unwrap();
            if !*done {
                let _ = cvar.wait_timeout(done, Duration::from_secs(5)).unwrap();
            }
        },
        move |code| {
            let _ = tx_to.send(code);
        },
    );
    let code = rx_to.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(code, 1, "timeout do watchdog deve disparar saída com código 1");
    assert!(started.elapsed() < Duration::from_secs(2));

    // Libera thread bloqueada para limpeza do processo de teste.
    let (lock, cvar) = &*unblock;
    *lock.lock().unwrap() = true;
    cvar.notify_all();
}

#[test]
fn queue_saturation_reconciliation_and_window_close_preserves_confirmed_exports() {
    let tmp = unique_dir("exports-survival");
    let buffer_parent = tmp.join("Buffer");
    let export_root = tmp.join("Clips");
    fs::create_dir_all(&buffer_parent).unwrap();
    fs::create_dir_all(&export_root).unwrap();

    let managed = ManagedBufferRoot::initialize(&buffer_parent, None).unwrap();
    let db_path = managed.dir().join("index.sqlite");

    // Prepara sessão + segmento `ready` para testar planos não confirmados vs exportação confirmada.
    let init_cfg = InitSegmentConfig::synthetic(1280, 720);
    let init_bytes = build_init_segment(&init_cfg).unwrap();
    let init_rel = "sessions/s1/init.mp4";
    let init_abs = managed.resolve_safe_rel_path(init_rel).unwrap();
    fs::create_dir_all(init_abs.parent().unwrap()).unwrap();
    fs::write(&init_abs, &init_bytes).unwrap();

    let mut idx = StoreIndex::open(&db_path).unwrap();
    let game = idx.upsert_game("c:\\games\\clip.exe", "ClipGame").unwrap();
    let session = idx
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: managed.dir_string(),
            init_path: init_rel.to_string(),
            init_bytes: init_bytes.len() as u64,
            started_utc_ms: 1_750_000_000_000,
            qpc_origin: 1,
            qpc_frequency: 10_000_000,
            width: 1280,
            height: 720,
            config_hash: init_cfg.compute_config_hash_hex(),
        })
        .unwrap();

    let tracks = build_synthetic_fragment_tracks(0, 0, 5_000, 1);
    let built = build_fragment_m4s(
        &tracks,
        &FragmentMetadataInput {
            session_id: session.session_id as u64,
            seq: 1,
            run_no: 1,
            start_ms: 0,
            end_ms: 5_000,
            start_utc_ms: 1_750_000_000_000,
            end_utc_ms: 1_750_000_005_000,
            break_reason: BreakReason::Initial,
            source_mask: 7,
            audio_trims: AudioTrimMap::default(),
            config_hash_sha256: init_cfg.compute_config_hash_bytes(),
        },
    )
    .unwrap();
    let seg_rel = "sessions/s1/seg_1.m4s";
    fs::write(managed.resolve_safe_rel_path(seg_rel).unwrap(), &built.bytes).unwrap();
    let seg_id = idx
        .reserve_segment_writing(&ReserveSegmentParams {
            session_id: session.session_id,
            seq: 1,
            run_no: 1,
            break_reason: BreakReason::Initial,
            provisional_start_ms: 0,
            provisional_end_ms: 5_000,
            provisional_start_utc_ms: 1_750_000_000_000,
            provisional_end_utc_ms: 1_750_000_005_000,
            rel_path: seg_rel.to_string(),
            source_mask: 7,
        })
        .unwrap();
    idx.prepare_segment(&PrepareSegmentParams {
        segment_id: seg_id,
        start_ms: 0,
        end_ms: 5_000,
        start_utc_ms: 1_750_000_000_000,
        end_utc_ms: 1_750_000_005_000,
        size_bytes: built.bytes.len() as u64,
        checksum: built.file_sha256_hex.clone(),
        source_mask: 7,
        audio_trims: AudioTrimMap::default(),
    })
    .unwrap();
    idx.commit_segment_ready(seg_id, &[], &[]).unwrap();
    drop(idx);

    let pause_gate = Arc::new((Mutex::new(false), Condvar::new()));
    let mut cfg = AppConfig::default();
    cfg.buffer_root = buffer_parent;
    cfg.export_root = export_root.clone();

    let mut opts = EngineOptions::default();
    opts.home_dir = Some(tmp.clone());
    opts.config_path = Some(tmp.join("config.json"));
    opts.db_path = Some(db_path.clone());
    opts.managed_root = Some(managed);
    opts.initial_config = Some(cfg);
    opts.volume_provider = Some(Arc::new(FakeVolumeSpaceProvider::new(100_000_000_000)));
    opts.test_pause_gate = Some(Arc::clone(&pause_gate));

    let engine = IzanagiEngine::start(opts, Arc::new(NoopEventSink)).expect("start engine");
    let handle = engine.handle();

    // 1) Cria um plano NÃO confirmado (`planning`) e um plano CONFIRMADO (`queued`).
    let unconfirmed_id = match handle
        .call(
            Command::CreateExportPlan {
                session_id: session.session_id,
                game_name: "ClipGame".to_string(),
                in_ms: 0,
                out_ms: 4_000,
                mode: ExportMode::Mixed,
                local_path: export_root.join("unconfirmed.mp4").to_string_lossy().into_owned(),
                segment_ids: vec![seg_id],
                ttl_ms: Some(60_000),
            },
            Duration::from_secs(5),
        )
        .unwrap()
    {
        CommandReply::ExportPlanCreated { export_id, .. } => export_id,
        other => panic!("inesperado: {other:?}"),
    };

    let (confirmed_id, plan_id, req_key) = match handle
        .call(
            Command::CreateExportPlan {
                session_id: session.session_id,
                game_name: "ClipGame".to_string(),
                in_ms: 0,
                out_ms: 4_000,
                mode: ExportMode::Mixed,
                local_path: export_root.join("confirmed.mp4").to_string_lossy().into_owned(),
                segment_ids: vec![seg_id],
                ttl_ms: Some(60_000),
            },
            Duration::from_secs(5),
        )
        .unwrap()
    {
        CommandReply::ExportPlanCreated {
            export_id,
            plan_id,
            request_key,
        } => (export_id, plan_id, request_key),
        other => panic!("inesperado: {other:?}"),
    };

    handle
        .call(
            Command::ConfirmExportPlan {
                plan_id,
                request_key: req_key,
                upload: false,
            },
            Duration::from_secs(5),
        )
        .expect("confirmar export");

    // Simula fechamento/destruição de `main`: executa `ReleaseAllUnconfirmedPlans`.
    let released = match handle
        .call(Command::ReleaseAllUnconfirmedPlans, Duration::from_secs(5))
        .unwrap()
    {
        CommandReply::AllUnconfirmedPlansReleased { deleted_count } => deleted_count,
        other => panic!("inesperado: {other:?}"),
    };
    assert_eq!(released, 1, "deve liberar apenas o plano não confirmado");

    // Verifica: plano não confirmado foi removido; exportação confirmada sobrevive intacta em `queued`!
    let ro = StoreIndex::open_read_only(&db_path).unwrap();
    assert!(ro.get_export(unconfirmed_id).unwrap().is_none());
    let confirmed = ro
        .get_export(confirmed_id)
        .unwrap()
        .expect("exportação confirmada deve sobreviver ao fechamento da janela");
    assert_eq!(confirmed.state, ExportDbState::Queued);
    assert_eq!(ro.get_export_pinned_segment_ids(confirmed_id).unwrap(), vec![seg_id]);
    drop(ro);

    // 2) Saturação de fila (`QueueFull`) seguida de reconciliação normal após destravar o gate.
    {
        let (lock, _) = &*pause_gate;
        *lock.lock().unwrap() = true;
    }
    let _first = handle.submit(Command::GetSnapshot).expect("primeiro comando entra no loop");
    std::thread::sleep(Duration::from_millis(25));

    let mut queued = Vec::new();
    let mut saw_queue_full = false;
    for _ in 0..(COMMAND_QUEUE_CAPACITY + 8) {
        match handle.submit(Command::GetSnapshot) {
            Ok(rx) => queued.push(rx),
            Err(CoreError::QueueFull { capacity }) => {
                assert_eq!(capacity, COMMAND_QUEUE_CAPACITY);
                saw_queue_full = true;
                break;
            }
            Err(other) => panic!("erro inesperado na saturação: {other:?}"),
        }
    }
    assert!(saw_queue_full, "fila cheia deve retornar CoreError::QueueFull");

    // Libera gate e verifica que todos os comandos drenam e a reconciliação funciona normalmente.
    {
        let (lock, cvar) = &*pause_gate;
        *lock.lock().unwrap() = false;
        cvar.notify_all();
    }
    for rx in queued {
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(5)),
            Ok(CommandReply::Snapshot(_))
        ));
    }

    let report = engine.shutdown().expect("shutdown");
    assert_eq!(report.released_plans, 0);
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn reveal_export_validates_real_disk_presence_for_single_and_multipart_without_inventing_paths() {
    use izanagi_app_lib::commands::resolve_reveal_export_target;
    use izanagi_core::store::index::{ExportOutcomeRecord, ExportRecord};

    let tmp = unique_dir("reveal-export");
    let part1 = tmp.join("clipe_part01.mp4");
    let part2 = tmp.join("clipe_part02.mp4");
    fs::write(&part1, b"mp4-part-1").unwrap();
    fs::write(&part2, b"mp4-part-2").unwrap();

    let make_outcome = |state: ExportDbState, output_paths: Vec<String>| ExportOutcomeRecord {
        export: ExportRecord {
            export_id: 7,
            request_key: "reveal-7".to_string(),
            session_id: Some(1),
            game_name: "RevealGame".to_string(),
            in_ms: 0,
            out_ms: 10_000,
            mode: "mixed".to_string(),
            local_path: part1.to_string_lossy().into_owned(),
            state,
            plan_id: Some("split-7".to_string()),
            expires_utc_ms: None,
            tail_snapshot_path: None,
        },
        actual_in_ms: Some(0),
        actual_out_ms: Some(10_000),
        local_size_bytes: Some(20),
        local_checksum: Some("0".repeat(64)),
        error_code: None,
        output_paths,
        upload_state: "off".to_string(),
        created_utc_ms: 1_700_000_000_000,
        updated_utc_ms: 1_700_000_001_000,
    };

    let paths = vec![
        part1.to_string_lossy().into_owned(),
        part2.to_string_lossy().into_owned(),
    ];
    let ready = make_outcome(ExportDbState::LocalReady, paths.clone());

    // Parte 0 e Parte 1 existem no disco.
    assert_eq!(resolve_reveal_export_target(&ready, None).unwrap(), part1);
    assert_eq!(resolve_reveal_export_target(&ready, Some(1)).unwrap(), part2);

    // Índice fora do intervalo retorna erro claro.
    assert!(resolve_reveal_export_target(&ready, Some(2)).is_err());

    // Estado não `local_ready` é recusado.
    let queued = make_outcome(ExportDbState::Queued, paths.clone());
    assert!(resolve_reveal_export_target(&queued, Some(0)).is_err());

    // Se a parte 2 for removida externamente do disco, falha sem inventar caminho nem cair para parte 1.
    fs::remove_file(&part2).unwrap();
    let missing_err = resolve_reveal_export_target(&ready, Some(1)).unwrap_err();
    assert!(
        missing_err.contains("removido") || missing_err.contains("existe"),
        "mensagem inesperada: {missing_err}"
    );

    // Exportações antigas sem `output_paths` usam `local_path` enquanto o arquivo existir.
    let legacy = make_outcome(ExportDbState::LocalReady, Vec::new());
    assert_eq!(resolve_reveal_export_target(&legacy, None).unwrap(), part1);
    fs::remove_file(&part1).unwrap();
    assert!(resolve_reveal_export_target(&legacy, None).is_err());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn mic_test_controller_enforces_single_session_idempotent_stop_and_generation_cleanup() {
    use izanagi_app_lib::commands::MicTestController;

    let ctrl = MicTestController::new();
    assert!(!ctrl.is_active());
    assert_eq!(ctrl.active_generation(), None);

    // Inicia sessão 1 na geração 1.
    let (id1, flag1) = ctrl.start_new(1);
    assert!(ctrl.is_active());
    assert_eq!(ctrl.active_generation(), Some(1));
    assert!(!flag1.load(Ordering::Acquire));

    // Iniciar sessão 2 cancela imediatamente a sessão 1.
    let (id2, flag2) = ctrl.start_new(1);
    assert_ne!(id1, id2);
    assert!(flag1.load(Ordering::Acquire));
    assert!(!flag2.load(Ordering::Acquire));

    // Parar com ID obsoleto NÃO derruba a sessão atual.
    assert!(!ctrl.stop(Some(id1)));
    assert!(ctrl.is_active());

    // Destruição da janela de outra geração não derruba a geração 1; geração 1 derruba e sinaliza stop_flag.
    ctrl.stop_for_generation(99);
    assert!(ctrl.is_active());
    ctrl.stop_for_generation(1);
    assert!(!ctrl.is_active());
    assert!(flag2.load(Ordering::Acquire));

    // Stop idempotente quando já parado retorna false sem pânico.
    assert!(!ctrl.stop(None));
    ctrl.stop_all();
    assert!(!ctrl.is_active());
}

#[test]
fn monitor_and_meter_share_the_same_cancellation_on_stop_destroy_and_exit() {
    let ctrl = izanagi_app_lib::commands::MicTestController::new();
    for action in 0..3 {
        let (id, cancel) = ctrl.start_new(7);
        let monitor = cancel.clone();
        match action {
            0 => assert!(ctrl.stop(Some(id))),
            1 => ctrl.stop_for_generation(7),
            _ => ctrl.stop_all(),
        }
        assert!(monitor.load(Ordering::Acquire));
        assert!(!ctrl.is_active());
    }
}
