use izanagi_core::capture::CropRect;
use izanagi_core::engine::{
    ActorEffect, AppConfig, BreakReason, CaptureReadiness, Clock, ConfigError, ConfigPatch,
    DaemonActor, DaemonEvent, DaemonState, FakeClock, MediaFaultKind, PauseReason,
    SessionEndReason, DEFAULT_ESTIMATED_JPEG_BYTES, DEFAULT_THUMBNAIL_INTERVAL_SECS, GB_DECIMAL,
};
use izanagi_core::detect::{
    classify_geometry, AuthorizationSource, CatalogGameRule, DetectionDecision,
    ForegroundWindowSnapshot, GameIdentity, GeometryKind, ModuleProbeStatus, MonitorGeometry,
    ProcessRuntimeIdentity, RectPx, VetoReason, WindowStyleFlags,
};
use std::path::PathBuf;
use std::sync::Arc;

const BASE_UTC_MS: i64 = 1_740_000_000_000;

fn make_config() -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.buffer_root = PathBuf::from("C:\\IzanagiTest\\Buffer");
    cfg.export_root = PathBuf::from("C:\\IzanagiTest\\Clips");
    cfg.known_catalog = vec![
        CatalogGameRule::new("C:\\Games\\GameA\\game_a.exe", "Game A"),
        CatalogGameRule::new("C:\\Games\\GameB\\game_b.exe", "Game B"),
    ];
    cfg.normalize();
    cfg
}

fn game_snapshot(
    hwnd: u64,
    pid: u32,
    creation_time: u64,
    exe_path: &str,
    display_name: &str,
) -> ForegroundWindowSnapshot {
    ForegroundWindowSnapshot {
        runtime: ProcessRuntimeIdentity {
            hwnd,
            pid,
            process_creation_time_100ns: creation_time,
        },
        persistent_identity: Some(GameIdentity::from_exe_path(exe_path, display_name)),
        window_rect: RectPx::from_size(1920, 1080),
        client_rect: RectPx::from_size(1920, 1080),
        monitor: MonitorGeometry::new(1920, 1080, 100),
        style: WindowStyleFlags::default(),
        wgc_available: true,
        has_audio_activity: true,
        module_probe: ModuleProbeStatus::Loaded(vec!["d3d11.dll".to_string()]),
        is_screen_locked: false,
        is_system_suspended: false,
    }
}

fn desktop_browser_snapshot() -> ForegroundWindowSnapshot {
    ForegroundWindowSnapshot {
        runtime: ProcessRuntimeIdentity {
            hwnd: 9001,
            pid: 9900,
            process_creation_time_100ns: 55_000,
        },
        persistent_identity: Some(GameIdentity::from_exe_path(
            "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
            "Google Chrome",
        )),
        window_rect: RectPx::from_size(1920, 1080),
        client_rect: RectPx::from_size(1920, 1080),
        monitor: MonitorGeometry::new(1920, 1080, 100),
        style: WindowStyleFlags::default(),
        wgc_available: true,
        has_audio_activity: true,
        module_probe: ModuleProbeStatus::Loaded(vec!["d3d11.dll".to_string()]),
        is_screen_locked: false,
        is_system_suspended: false,
    }
}

fn start_recording_game_a(
    actor: &mut DaemonActor,
    clock: &FakeClock,
    snap_a: &ForegroundWindowSnapshot,
) -> (u64, u64) {
    actor.handle(DaemonEvent::Arm);
    assert!(matches!(actor.state(), DaemonState::Armed));

    // Entrada em Candidate: antes de 750 ms não inicia gravação.
    let effects = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(matches!(actor.state(), DaemonState::Candidate(_)));
    assert!(!effects
        .iter()
        .any(|e| matches!(e, ActorEffect::StartSession { .. })));

    clock.advance_ms(500);
    actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap_a.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(
        matches!(actor.state(), DaemonState::Candidate(_)),
        "não deve promover antes da estabilidade mínima de 750 ms"
    );

    clock.advance_ms(250);
    let effects = actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap_a.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(effects
        .iter()
        .any(|e| matches!(e, ActorEffect::StartSession { .. })));

    let active = actor
        .active_session()
        .expect("deve estar gravando Game A após 750 ms");
    assert!(active.awaiting_idr);
    assert_eq!(active.run_no, 0);
    let session_id = active.session_id;
    let gen = active.generation;

    // Confirma recebimento do primeiro IDR.
    actor.handle(DaemonEvent::FirstIdrConfirmed { generation: gen });
    assert!(!actor.active_session().unwrap().awaiting_idr);
    assert!(actor.should_accept_capture_callback(gen, &snap_a.runtime));

    (session_id, gen)
}

#[test]
fn alt_tab_2s_12s_and_5min_keep_same_session_and_release_pools_at_10s() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let mut cfg = make_config();
    cfg.pause_on_focus_loss = true;
    let mut actor = DaemonActor::new(Arc::new(clock.clone()), cfg).unwrap();
    let snap_a = game_snapshot(101, 1000, 111_111, "C:\\Games\\GameA\\game_a.exe", "Game A");
    let browser = desktop_browser_snapshot();

    let (session_id, gen0) = start_recording_game_a(&mut actor, &clock, &snap_a);

    // 1) A -> Alt+Tab de 2 s -> A (mesma sessão, pools NÃO liberados antes de 10 s).
    clock.advance_secs(5);
    let effects = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: browser.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(matches!(actor.state(), DaemonState::Paused(_)));
    assert!(!actor.should_accept_capture_callback(gen0, &snap_a.runtime));
    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::InvalidateGeneration {
            session_id: sid,
            generation: g,
            reason: PauseReason::FocusLost
        } if *sid == session_id && *g == gen0
    )));
    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::SealSafeSegment {
            session_id: sid,
            run_no: 0,
            ..
        } if *sid == session_id
    )));

    clock.advance_secs(2);
    let effects_reconcile = actor.handle(DaemonEvent::Reconcile {
        foreground: Some(browser.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(!effects_reconcile
        .iter()
        .any(|e| matches!(e, ActorEffect::ReleaseIdlePools { .. })));
    assert!(!actor.paused_session().unwrap().resources_released);

    let effects_resume_2s = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(effects_resume_2s.iter().any(|e| matches!(
        e,
        ActorEffect::ResumeSession {
            session_id: sid,
            run_no: 1,
            reacquired_resources: false,
            break_reason: BreakReason::Focus,
            gap_start_ms: 5_000,
            gap_end_ms: 7_000,
            ..
        } if *sid == session_id
    )));
    let active_after_2s = actor.active_session().unwrap();
    assert_eq!(active_after_2s.session_id, session_id);
    assert_eq!(active_after_2s.run_no, 1);
    assert!(active_after_2s.generation > gen0);
    assert!(active_after_2s.awaiting_idr);
    let gen1 = active_after_2s.generation;

    // 2) A -> Alt+Tab de 12 s -> A (libera pools aos 10 s, mas mantém a mesma sessão!).
    clock.advance_secs(3);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: browser.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(!actor.should_accept_capture_callback(gen1, &snap_a.runtime));

    clock.advance_secs(10);
    let effects_10s = actor.handle(DaemonEvent::Reconcile {
        foreground: Some(browser.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(effects_10s.iter().any(|e| matches!(
        e,
        ActorEffect::ReleaseIdlePools {
            session_id: sid,
            paused_duration_ms: 10_000
        } if *sid == session_id
    )));
    assert!(actor.paused_session().unwrap().resources_released);

    clock.advance_secs(2); // total 12 s
    let effects_resume_12s = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(effects_resume_12s.iter().any(|e| matches!(
        e,
        ActorEffect::ResumeSession {
            session_id: sid,
            run_no: 2,
            reacquired_resources: true,
            recreate_device: true,
            break_reason: BreakReason::Focus,
            ..
        } if *sid == session_id
    )));
    assert_eq!(actor.active_session().unwrap().session_id, session_id);
    assert_eq!(actor.active_session().unwrap().run_no, 2);

    // 3) A -> Alt+Tab de 5 min (300 s) -> A (mesma sessão preservada; inclusive com novo HWND no mesmo processo).
    clock.advance_secs(5);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: browser.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    clock.advance_secs(300);
    actor.handle(DaemonEvent::Reconcile {
        foreground: Some(browser),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(actor.paused_session().unwrap().resources_released);

    let mut snap_a_new_hwnd = snap_a.clone();
    snap_a_new_hwnd.runtime.hwnd = 202;
    let effects_resume_5min = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a_new_hwnd.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(effects_resume_5min.iter().any(|e| matches!(
        e,
        ActorEffect::ResumeSession {
            session_id: sid,
            run_no: 3,
            hwnd_changed: true,
            reacquired_resources: true,
            gap_start_ms,
            gap_end_ms,
            ..
        } if *sid == session_id && (gap_end_ms - gap_start_ms) == 300_000
    )));
    let active_after_5min = actor.active_session().unwrap();
    assert_eq!(active_after_5min.session_id, session_id);
    assert_eq!(active_after_5min.run_no, 3);
    assert_eq!(active_after_5min.runtime.hwnd, 202);
    assert!(active_after_5min.awaiting_idr);
}

#[test]
fn switch_a_to_b_closes_a_and_starts_new_session_only_after_stability() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let mut actor = DaemonActor::new(Arc::new(clock.clone()), make_config()).unwrap();
    let snap_a = game_snapshot(101, 1000, 111_111, "C:\\Games\\GameA\\game_a.exe", "Game A");
    let snap_b = game_snapshot(201, 2000, 222_222, "C:\\Games\\GameB\\game_b.exe", "Game B");

    let (session_a, _) = start_recording_game_a(&mut actor, &clock, &snap_a);

    // Troca breve (< 750 ms) para B e retorno a A não encerra A.
    clock.advance_secs(4);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_b.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(matches!(actor.state(), DaemonState::Paused(_)));
    clock.advance_ms(400);
    actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap_b.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(matches!(actor.state(), DaemonState::Paused(_)));

    // Volta para A antes de B confirmar: mesma sessão A.
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert_eq!(actor.active_session().unwrap().session_id, session_a);

    // Agora troca confirmada A -> B (>= 750 ms).
    clock.advance_secs(2);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_b.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    clock.advance_ms(750);
    let effects = actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap_b.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });

    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::CloseSession {
            session_id: sid,
            reason: SessionEndReason::Switch,
            ..
        } if *sid == session_a
    )));
    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::StartSession {
            session_id: sid,
            run_no: 0,
            ..
        } if *sid != session_a
    )));

    let active_b = actor.active_session().unwrap();
    assert_ne!(active_b.session_id, session_a);
    assert_eq!(active_b.identity.exe_key, "c:\\games\\gameb\\game_b.exe");
    assert_eq!(active_b.run_no, 0);
    assert!(active_b.awaiting_idr);
}

#[test]
fn screen_lock_and_suspend_pause_immediately_and_block_capture_until_unlock() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let mut actor = DaemonActor::new(Arc::new(clock.clone()), make_config()).unwrap();
    let snap_a = game_snapshot(101, 1000, 111_111, "C:\\Games\\GameA\\game_a.exe", "Game A");

    let (session_a, gen0) = start_recording_game_a(&mut actor, &clock, &snap_a);

    // Bloqueio de tela corta imediatamente e rejeita callbacks antigos.
    let lock_effects = actor.handle(DaemonEvent::ScreenLocked);
    assert!(matches!(actor.state(), DaemonState::Paused(_)));
    assert!(!actor.should_accept_capture_callback(gen0, &snap_a.runtime));
    assert!(lock_effects.iter().any(|e| matches!(
        e,
        ActorEffect::InvalidateGeneration {
            reason: PauseReason::ScreenLocked,
            ..
        }
    )));

    // Mesmo recebendo foreground do jogo enquanto bloqueado, nunca grava.
    clock.advance_secs(5);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(matches!(actor.state(), DaemonState::Paused(_)));

    // Desbloqueio e retorno do foco retomam a mesma sessão.
    actor.handle(DaemonEvent::ScreenUnlocked);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert_eq!(actor.active_session().unwrap().session_id, session_a);
    assert_eq!(actor.active_session().unwrap().run_no, 1);

    // Suspensão do sistema também pausa imediatamente e retoma após acordar.
    actor.handle(DaemonEvent::SystemSuspended);
    assert!(matches!(actor.state(), DaemonState::Paused(_)));
    clock.simulate_suspend_ms(60_000);
    actor.handle(DaemonEvent::SystemResumed);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a,
        readiness: CaptureReadiness::all_ready(),
    });
    assert_eq!(actor.active_session().unwrap().session_id, session_a);
    assert_eq!(actor.active_session().unwrap().run_no, 2);
}

#[test]
fn recycled_pid_never_inherits_previous_session() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let mut cfg = make_config();
    cfg.pause_on_focus_loss = true;
    let mut actor = DaemonActor::new(Arc::new(clock.clone()), cfg).unwrap();
    let snap_a_old = game_snapshot(101, 4200, 100_000, "C:\\Games\\GameA\\game_a.exe", "Game A");
    let browser = desktop_browser_snapshot();

    let (old_session_id, _) = start_recording_game_a(&mut actor, &clock, &snap_a_old);

    // Pausa A via Alt+Tab.
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: browser,
        readiness: CaptureReadiness::all_ready(),
    });
    assert_eq!(actor.paused_session().unwrap().session_id, old_session_id);

    // O SO recicla o mesmo PID 4200 com novo process_creation_time_100ns (200_000 != 100_000),
    // mesmo rodando o mesmo executável GameA!
    let snap_a_recycled =
        game_snapshot(505, 4200, 200_000, "C:\\Games\\GameA\\game_a.exe", "Game A");
    let effects = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a_recycled.clone(),
        readiness: CaptureReadiness::all_ready(),
    });

    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::CloseSession {
            session_id: sid,
            reason: SessionEndReason::ProcessExited,
            ..
        } if *sid == old_session_id
    )));
    // Novo processo precisa passar por Candidate (750 ms) e criar NOVA sessão.
    assert!(matches!(actor.state(), DaemonState::Candidate(_)));

    clock.advance_ms(750);
    actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap_a_recycled),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });

    let new_active = actor.active_session().unwrap();
    assert_ne!(
        new_active.session_id, old_session_id,
        "PID reciclado jamais pode herdar a sessão anterior"
    );
    assert_eq!(new_active.run_no, 0);
}

#[test]
fn access_denied_toolhelp_is_neutral_and_blocklist_overrides_allowlist() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let mut cfg = make_config();
    // Mesmo que o usuário coloque chrome.exe na allowlist, o bloqueio prevalece (seção 5.1).
    cfg.allowlist.push("chrome.exe".to_string());
    // Jogo protegido por anti-cheat listado na allowlist (pode rodar em modo janela e sem módulos legíveis).
    cfg.allowlist
        .push("C:\\Games\\AntiCheatGame\\ac_game.exe".to_string());
    cfg.normalize();

    let mut actor = DaemonActor::new(Arc::new(clock.clone()), cfg).unwrap();

    // 1) Blocklist vence allowlist (Chrome fullscreen + D3D11 + áudio continua bloqueado).
    let chrome = desktop_browser_snapshot();
    assert_eq!(
        actor.rules().evaluate(&chrome),
        DetectionDecision::Rejected(VetoReason::Blocklisted)
    );

    // 2) Jogo reconhecido com ERROR_ACCESS_DENIED no ToolHelp e em modo janela continua elegível.
    let mut protected_game = game_snapshot(
        301,
        3000,
        333_333,
        "C:\\Games\\AntiCheatGame\\ac_game.exe",
        "AntiCheat Game",
    );
    protected_game.window_rect = RectPx::new(100, 100, 1380, 820);
    protected_game.client_rect = RectPx::new(100, 100, 1380, 820);
    protected_game.module_probe = ModuleProbeStatus::AccessDenied;

    assert!(matches!(
        actor.rules().evaluate(&protected_game),
        DetectionDecision::Authorized {
            source: AuthorizationSource::Allowlist,
            geometry: GeometryKind::Windowed,
            ..
        }
    ));

    // 3) Binário inédito com ToolHelp AccessDenied sem áudio é rejeitado (sem evidência).
    let mut unknown_silent = game_snapshot(
        401,
        4000,
        444_444,
        "C:\\Indie\\MysteryApp\\mystery.exe",
        "Mystery App",
    );
    unknown_silent.module_probe = ModuleProbeStatus::AccessDenied;
    unknown_silent.has_audio_activity = false;
    assert_eq!(
        actor.rules().evaluate(&unknown_silent),
        DetectionDecision::Rejected(VetoReason::InsufficientEvidence)
    );

    // 4) Tela cheia e DLL gráfica autorizam após a estabilidade.
    let unknown_dx11 = game_snapshot(
        402,
        4001,
        444_445,
        "C:\\Indie\\NewGame\\new_game.exe",
        "New Game",
    );
    actor.handle(DaemonEvent::Arm);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: unknown_dx11.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    clock.advance_ms(750);
    actor.handle(DaemonEvent::Reconcile {
        foreground: Some(unknown_dx11),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(actor.active_session().is_some());

    // 5) Identidade ilegível nunca autoriza captura.
    let mut unreadable = protected_game;
    unreadable.persistent_identity = None;
    assert_eq!(
        actor.rules().evaluate(&unreadable),
        DetectionDecision::Rejected(VetoReason::UnreadableIdentity)
    );
}

#[test]
fn ultrawide_32_9_fullscreen_crop_and_centered_16_9_pillarbox_detection() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let mut cfg = make_config();
    cfg.ultrawide_16_9_crop = true;
    let mut actor = DaemonActor::new(Arc::new(clock.clone()), cfg).unwrap();

    // 1) Monitor 32:9 (5120x1440) com jogo em fullscreen ultrawide e crop 16:9 ativado.
    let mut uw_full = game_snapshot(501, 5000, 555_555, "C:\\Games\\GameA\\game_a.exe", "Game A");
    uw_full.monitor = MonitorGeometry::new(5120, 1440, 125);
    uw_full.window_rect = RectPx::from_size(5120, 1440);
    uw_full.client_rect = RectPx::from_size(5120, 1440);

    assert_eq!(
        classify_geometry(uw_full.window_rect, uw_full.monitor),
        GeometryKind::UltrawideFullscreen
    );
    match actor.rules().evaluate(&uw_full) {
        DetectionDecision::Authorized {
            geometry,
            ultrawide_crop,
            ..
        } => {
            assert_eq!(geometry, GeometryKind::UltrawideFullscreen);
            assert_eq!(
                ultrawide_crop,
                Some(CropRect {
                    x: 1280,
                    y: 0,
                    width: 2560,
                    height: 1440,
                })
            );
        }
        other => panic!("esperava Authorized ultrawide, recebeu {other:?}"),
    }

    // 2) Jogo 16:9 (2560x1440) centralizado com margens simétricas em monitor 32:9 (5120x1440).
    let mut uw_centered = game_snapshot(
        502,
        5001,
        555_556,
        "C:\\Indie\\PillarboxedGame\\pillar.exe",
        "Pillarboxed Game",
    );
    uw_centered.monitor = MonitorGeometry::new(5120, 1440, 100);
    uw_centered.window_rect = RectPx::new(1280, 0, 3840, 1440);
    uw_centered.client_rect = RectPx::new(1280, 0, 3840, 1440);

    assert_eq!(
        classify_geometry(uw_centered.window_rect, uw_centered.monitor),
        GeometryKind::CenteredPillarboxed {
            left_margin_px: 1280,
            right_margin_px: 1280,
        }
    );
    assert!(matches!(
        actor.rules().evaluate(&uw_centered),
        DetectionDecision::SuggestConfirmation {
            geometry: GeometryKind::CenteredPillarboxed {
                left_margin_px: 1280,
                right_margin_px: 1280,
            },
            ..
        }
    ));

    // Inicia gravação no jogo ultrawide e verifica propagação do CropRect no StartSession.
    actor.handle(DaemonEvent::Arm);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: uw_full.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    clock.advance_ms(750);
    let effects = actor.handle(DaemonEvent::Reconcile {
        foreground: Some(uw_full),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::StartSession {
            geometry: GeometryKind::UltrawideFullscreen,
            ultrawide_crop: Some(CropRect {
                x: 1280,
                y: 0,
                width: 2560,
                height: 1440
            }),
            ..
        }
    )));
}

#[test]
fn config_validation_revision_conflict_atomic_persistence_and_fault_recovery() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let cfg = make_config();

    // Persistência atômica e round-trip em disco.
    let tmp_dir = std::env::temp_dir().join(format!("izanagi-b1-test-{}", std::process::id()));
    let cfg_path = tmp_dir.join("config.json");
    cfg.save_atomic(&cfg_path).expect("salvar config atômico");
    let loaded = AppConfig::load_from_file(&cfg_path).expect("carregar config salvo");
    assert_eq!(loaded, cfg);
    let _ = std::fs::remove_dir_all(&tmp_dir);

    // Estimativa de orçamento 7.3 com perfil padrão.
    let est = cfg.estimate_storage_budget(
        0,
        50 * GB_DECIMAL,
        DEFAULT_ESTIMATED_JPEG_BYTES,
        DEFAULT_THUMBNAIL_INTERVAL_SECS,
    );
    assert_eq!(est.bytes_per_second, 1_599_280);

    // Conflito de revisão otimista no ator.
    let mut actor = DaemonActor::new(Arc::new(clock.clone()), cfg).unwrap();
    let rev2 = actor
        .apply_config_patch(
            1,
            ConfigPatch {
                strict_mode: Some(true),
                ..Default::default()
            },
        )
        .expect("patch com revisão correta deve aplicar");
    assert_eq!(rev2, 2);
    assert_eq!(
        actor.apply_config_patch(
            1,
            ConfigPatch {
                strict_mode: Some(false),
                ..Default::default()
            }
        ),
        Err(ConfigError::RevisionConflict {
            expected: 1,
            actual: 2
        })
    );

    // Em modo estrito, apenas allowlist explícita é autorizada (catálogo é rejeitado).
    let snap_a = game_snapshot(101, 1000, 111_111, "C:\\Games\\GameA\\game_a.exe", "Game A");
    assert_eq!(
        actor.rules().evaluate(&snap_a),
        DetectionDecision::Rejected(VetoReason::StrictModeOnlyAllowlist)
    );

    // Desliga modo estrito e testa falha de dispositivo com e sem mudança de configuração de mídia.
    actor
        .apply_config_patch(
            2,
            ConfigPatch {
                strict_mode: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    let (sid1, _) = start_recording_game_a(&mut actor, &clock, &snap_a);

    // DeviceLost sem mudança de mídia -> pausa, emite Fault e retoma na mesma sessão com recreate_device.
    let fault_effects = actor.handle(DaemonEvent::MediaFault {
        kind: MediaFaultKind::DeviceLost,
        media_config_changed: false,
    });
    assert!(fault_effects.iter().any(|e| matches!(
        e,
        ActorEffect::Fault {
            session_id: Some(sid),
            kind: MediaFaultKind::DeviceLost
        } if *sid == sid1
    )));
    let resume_effects = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(resume_effects.iter().any(|e| matches!(
        e,
        ActorEffect::ResumeSession {
            session_id: sid,
            break_reason: BreakReason::Device,
            recreate_device: true,
            ..
        } if *sid == sid1
    )));

    // Falha com mudança de configuração de mídia -> encerra sessão antiga e inicia nova.
    actor.handle(DaemonEvent::MediaFault {
        kind: MediaFaultKind::DeviceLost,
        media_config_changed: true,
    });
    let restart_effects = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(restart_effects.iter().any(|e| matches!(
        e,
        ActorEffect::CloseSession {
            session_id: sid,
            reason: SessionEndReason::MediaConfigChanged,
            ..
        } if *sid == sid1
    )));
    assert_ne!(actor.active_session().unwrap().session_id, sid1);

    // Salto manual grande de UTC é sinalizado na reconciliação sem quebrar o relógio monotônico.
    clock.jump_utc_ms(120_000);
    let utc_effects = actor.handle(DaemonEvent::Reconcile {
        foreground: None,
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(utc_effects
        .iter()
        .any(|e| matches!(e, ActorEffect::UtcJumpDetected { drift_ms: 120_000 })));
    assert!(clock.now_qpc() > 0);
}

#[test]
fn snipping_overlay_keeps_game_process_and_resumes_as_another_run() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let mut cfg = make_config();
    cfg.pause_on_focus_loss = true;
    let mut actor = DaemonActor::new(Arc::new(clock.clone()), cfg).unwrap();
    let mut game = game_snapshot(101, 1000, 111_111, r"C:\Games\GameA\game_a.exe", "Game A");
    let (sid, _) = start_recording_game_a(&mut actor, &clock, &game);
    for _ in 0..3 {
        clock.advance_secs(1);
        actor.handle(DaemonEvent::Reconcile {
            foreground: Some(game_snapshot(5, 123, 42, "SnippingTool.exe", "Print")),
            tracked_process_alive: true,
            readiness: CaptureReadiness::all_ready(),
        });
        assert_eq!(actor.paused_session().unwrap().session_id, sid);
    }
    game.runtime.hwnd = 102;
    actor.handle(DaemonEvent::ForegroundChanged { snapshot: game, readiness: CaptureReadiness::all_ready() });
    let resumed = actor.active_session().unwrap();
    assert_eq!((resumed.session_id, resumed.run_no), (sid, 1));
}
