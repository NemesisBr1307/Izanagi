use izanagi::daemon::clock::{FakeClock, DEFAULT_FAKE_QPC_FREQUENCY};
use izanagi::daemon::config::{AppConfig, ConfigPatch, GB_DECIMAL};
use izanagi::daemon::shortcuts::ShortcutBinding;
use izanagi::daemon::{OpenUiDebouncer, UiSpawnDecision, UiSpawnGuard};
use izanagi::detect::{
    normalize_exe_key, AuthorizationSource, DetectionDecision, DetectionRules,
    ForegroundWindowSnapshot, GameIdentity, ModuleProbeStatus, MonitorGeometry,
    ProcessRuntimeIdentity, RectPx, VetoReason, WindowStyleFlags,
};
use izanagi::ipc::{
    IpcCommand, IpcEnvelope, IpcErrorCode, IpcResponsePayload, IpcRouter, IpcSessionState,
    SuggestedGameAction,
};
use izanagi::store::{ManagedBufferRoot, StoreIndex, BUFFER_SUBDIR, OWNERSHIP_MARKER_FILENAME};
use izanagi::ui::{dedup_exe_list_case_insensitive, SettingsDraft};
use izanagi::PROTOCOL_VERSION;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "izanagi_test_{tag}_{}_{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("criar diretório temporário de teste");
    dir
}

fn make_snapshot(
    exe_path: &str,
    display_name: &str,
    fullscreen: bool,
    module_probe: ModuleProbeStatus,
    has_audio_activity: bool,
) -> ForegroundWindowSnapshot {
    let monitor = MonitorGeometry {
        bounds: RectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        dpi_scale_percent: 100,
    };
    let window_rect = if fullscreen {
        monitor.bounds
    } else {
        RectPx {
            left: 100,
            top: 100,
            right: 1380,
            bottom: 820,
        }
    };
    ForegroundWindowSnapshot {
        runtime: ProcessRuntimeIdentity {
            hwnd: 0x1001,
            pid: 4242,
            process_creation_time_100ns: 99_999,
        },
        persistent_identity: Some(GameIdentity::from_exe_path(exe_path, display_name)),
        window_rect,
        client_rect: window_rect,
        monitor,
        style: WindowStyleFlags {
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_borderless: fullscreen,
            is_own_process: false,
            is_desktop_or_shell: false,
            window_class: "GameWindowClass".to_string(),
        },
        wgc_available: true,
        has_audio_activity,
        module_probe,
        is_screen_locked: false,
        is_system_suspended: false,
    }
}

fn auth_router(router: &IpcRouter, token: &str) -> IpcSessionState {
    let mut session = IpcSessionState::new(std::process::id());
    let resp = router.handle_envelope(
        IpcEnvelope {
            id: 1,
            command: IpcCommand::Hello {
                protocol_version: PROTOCOL_VERSION,
                auth_token: token.to_string(),
            },
        },
        &mut session,
    );
    assert!(matches!(resp.payload, IpcResponsePayload::HelloAck { .. }));
    session
}

#[test]
fn allowlist_and_blocklist_match_filename_and_full_path_case_insensitively() {
    let allow = vec![
        "  \"VALORANT-Win64-Shipping.EXE\"  ".to_string(),
        "C:/Games/Cyberpunk/bin/x64/Cyberpunk2077.exe".to_string(),
    ];
    let block = vec!["Cyberpunk2077.EXE".to_string()];
    let rules = DetectionRules::new(true, false, &allow, &block, &[]);

    // Match por nome simples (case-insensitive + aspas removidas), mesmo em modo janela.
    let val_snap = make_snapshot(
        r"C:\Riot Games\VALORANT\live\ShooterGame\Binaries\Win64\valorant-win64-shipping.exe",
        "VALORANT",
        false,
        ModuleProbeStatus::AccessDenied,
        false,
    );
    match rules.evaluate(&val_snap) {
        DetectionDecision::Authorized { source, .. } => {
            assert_eq!(source, AuthorizationSource::Allowlist);
        }
        other => panic!("esperava Authorized(Allowlist), veio {other:?}"),
    }

    // Blocklist (por nome simples) sempre prevalece sobre Allowlist (por caminho completo).
    let cp_snap = make_snapshot(
        r"c:\games\cyberpunk\bin\x64\cyberpunk2077.exe",
        "Cyberpunk 2077",
        true,
        ModuleProbeStatus::Loaded(vec!["d3d12.dll".into()]),
        true,
    );
    assert_eq!(
        rules.evaluate(&cp_snap),
        DetectionDecision::Rejected(VetoReason::Blocklisted)
    );

    // Em modo estrito, executável fora da allowlist é rejeitado explicitamente.
    let other_snap = make_snapshot(
        r"D:\SteamLibrary\steamapps\common\Hades\Hades.exe",
        "Hades",
        true,
        ModuleProbeStatus::Loaded(vec!["d3d11.dll".into()]),
        true,
    );
    assert_eq!(
        rules.evaluate(&other_snap),
        DetectionDecision::Rejected(VetoReason::StrictModeOnlyAllowlist)
    );

    // Fora do modo estrito, jogo inédito em tela cheia com DLL gráfica ou AccessDenied + áudio
    // gera SuggestConfirmation (nunca fica silenciosamente rejeitado).
    let open_rules = DetectionRules::new(false, false, &[], &[], &[]);
    assert!(matches!(
        open_rules.evaluate(&other_snap),
        DetectionDecision::SuggestConfirmation {
            has_graphics_dll: true,
            ..
        }
    ));

    let anticheat_audio_snap = make_snapshot(
        r"D:\Games\AntiCheatGame\Game.exe",
        "AntiCheatGame",
        true,
        ModuleProbeStatus::AccessDenied,
        true,
    );
    assert!(matches!(
        open_rules.evaluate(&anticheat_audio_snap),
        DetectionDecision::SuggestConfirmation {
            has_graphics_dll: false,
            has_audio_activity: true,
            module_probe_neutral: true,
            ..
        }
    ));
}

#[test]
fn set_config_persists_revision_and_switches_buffer_root_without_reverting() {
    let base = temp_test_dir("buffer_switch");
    let home_dir = base.join("home");
    let buffer_a = base.join("vol_c_buffer");
    let buffer_b = base.join("vol_e_buffer");
    let export_a = base.join("exports_a");
    let export_b = base.join("exports_b");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&export_a).unwrap();

    let config_file = home_dir.join("config.json");
    let mut initial_cfg = AppConfig::default();
    initial_cfg.buffer_root = buffer_a.clone();
    initial_cfg.export_root = export_a.clone();
    initial_cfg.save_atomic(&config_file).unwrap();

    let root_a = ManagedBufferRoot::initialize(&buffer_a, None).unwrap();
    let expected_uuid = root_a.marker().buffer_uuid.clone();
    fs::write(home_dir.join("buffer-id"), &expected_uuid).unwrap();
    let db_a = root_a.dir().join("index.sqlite");
    let store_a = StoreIndex::open(&db_a).unwrap();

    let clock = Arc::new(FakeClock::new(
        1_700_000_000_000,
        0,
        DEFAULT_FAKE_QPC_FREQUENCY,
    ));
    let allow_exit = Arc::new(AtomicBool::new(false));
    let router = IpcRouter::new("secret-token", Some(store_a), clock, allow_exit)
        .with_managed_root(root_a);
    router.set_app_config(initial_cfg.clone());
    router.configure_runtime_storage(
        config_file.clone(),
        home_dir.clone(),
        db_a.clone(),
        None,
        false,
    );
    let mut session = auth_router(&router, "secret-token");

    // Troca buffer_root e export_root para diretórios ainda inexistentes (simulando C:\ -> E:\).
    let patch = ConfigPatch {
        buffer_root: Some(buffer_b.clone()),
        export_root: Some(export_b.clone()),
        allowlist: Some(vec!["Valorant.exe".into(), "VALORANT.EXE".into()]),
        strict_mode: Some(true),
        ..Default::default()
    };
    let resp = router.handle_envelope(
        IpcEnvelope {
            id: 2,
            command: IpcCommand::SetConfig {
                expected_revision: 1,
                patch,
            },
        },
        &mut session,
    );

    let updated = match resp.payload {
        IpcResponsePayload::ConfigUpdated { config } => config,
        other => panic!("esperava ConfigUpdated, veio {other:?}"),
    };
    assert_eq!(updated.revision, 2);
    assert_eq!(updated.buffer_root, buffer_b);
    assert_eq!(updated.export_root, export_b);
    assert_eq!(updated.allowlist, vec!["valorant.exe".to_string()]);
    assert!(updated.strict_mode);

    // Verifica que config.json em disco foi atualizado e não reverteu.
    let reloaded = AppConfig::load_from_file(&config_file).unwrap();
    assert_eq!(reloaded.revision, 2);
    assert_eq!(reloaded.buffer_root, buffer_b);
    assert_eq!(reloaded.export_root, export_b);

    // Verifica criação segura da nova raiz gerenciada + marcador + SQLite no destino.
    let expected_managed_b = buffer_b.join(BUFFER_SUBDIR).join(&expected_uuid);
    assert!(expected_managed_b.join(OWNERSHIP_MARKER_FILENAME).exists());
    assert!(expected_managed_b.join("index.sqlite").exists());

    let (gen, bound_db, bound_root) = router.storage_binding().expect("storage binding ativo");
    assert_eq!(gen, 1);
    assert_eq!(bound_root.dir(), expected_managed_b.as_path());
    assert_eq!(bound_db, expected_managed_b.join("index.sqlite"));

    // Revisão obsoleta é rejeitada sem corromper o arquivo salvo.
    let stale_resp = router.handle_envelope(
        IpcEnvelope {
            id: 3,
            command: IpcCommand::SetConfig {
                expected_revision: 1,
                patch: ConfigPatch {
                    fps: Some(30),
                    ..Default::default()
                },
            },
        },
        &mut session,
    );
    match stale_resp.payload {
        IpcResponsePayload::Error(err) => assert_eq!(err.code, IpcErrorCode::InvalidRequest),
        other => panic!("esperava erro de conflito de revisão, veio {other:?}"),
    }

    // Export dentro do buffer é rejeitado sem sobrescrever config.json.
    let nested_resp = router.handle_envelope(
        IpcEnvelope {
            id: 4,
            command: IpcCommand::SetConfig {
                expected_revision: 2,
                patch: ConfigPatch {
                    export_root: Some(buffer_b.join("inside")),
                    ..Default::default()
                },
            },
        },
        &mut session,
    );
    match nested_resp.payload {
        IpcResponsePayload::Error(err) => assert_eq!(err.code, IpcErrorCode::InvalidRequest),
        other => panic!("esperava erro ExportInsideBuffer, veio {other:?}"),
    }
    assert_eq!(AppConfig::load_from_file(&config_file).unwrap().revision, 2);

    // Confirmação 1-clique de jogo sugerido persiste allowlist + catálogo no disco.
    let resolve_resp = router.handle_envelope(
        IpcEnvelope {
            id: 5,
            command: IpcCommand::ResolveSuggestedGame {
                exe_key: r"E:\Games\EldenRing\eldenring.exe".into(),
                display_name: "Elden Ring".into(),
                action: SuggestedGameAction::AllowAndRecord,
            },
        },
        &mut session,
    );
    match resolve_resp.payload {
        IpcResponsePayload::ConfigUpdated { config } => {
            assert_eq!(config.revision, 3);
            assert!(config
                .allowlist
                .contains(&normalize_exe_key(r"E:\Games\EldenRing\eldenring.exe")));
        }
        other => panic!("esperava ConfigUpdated em ResolveSuggestedGame, veio {other:?}"),
    }

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn settings_draft_protects_dirty_edits_from_polling_and_deduplicates_lists() {
    let mut initial = AppConfig::default();
    initial.buffer_root = PathBuf::from(r"C:\Izanagi\Buffer");
    initial.export_root = PathBuf::from(r"C:\Izanagi\Clips");
    let mut draft = SettingsDraft::from_config(
        initial.clone(),
        ShortcutBinding::default_mvp_bindings(),
        Vec::new(),
        1024,
        10 * GB_DECIMAL,
    );
    assert!(!draft.dirty);

    // Usuário edita buffer_root para E:\ e adiciona executáveis com duplicatas em caixas diferentes.
    draft.set_buffer_root(PathBuf::from(r"E:\IzanagiBuffer"));
    assert!(draft.dirty);
    assert!(draft.add_allowlist_entry("  \"Valorant.exe\"  "));
    assert!(!draft.add_allowlist_entry("valorant.EXE"));
    assert!(draft.add_allowlist_entry(r"C:\Games\Hades\Hades.exe"));
    assert!(!draft.add_allowlist_entry("c:/games/hades/hades.exe"));
    assert!(draft.add_blocklist_entry("Discord.exe"));
    assert!(!draft.add_blocklist_entry("DISCORD.EXE"));

    // Polling / reconexão trazendo o config antigo do daemon NÃO pode sobrescrever edições pendentes.
    let applied = draft.apply_remote_config_if_clean(
        initial.clone(),
        ShortcutBinding::default_mvp_bindings(),
        Vec::new(),
        2048,
        80 * GB_DECIMAL,
    );
    assert!(!applied);
    assert_eq!(draft.buffer_root_text, r"E:\IzanagiBuffer");
    assert_eq!(draft.allowlist_entries.len(), 2);
    assert_eq!(draft.blocklist_entries.len(), 1);
    // Métricas somente leitura ainda são atualizadas.
    assert_eq!(draft.managed_bytes, 2048);
    assert_eq!(draft.free_volume_bytes, 80 * GB_DECIMAL);

    // Remoção mantém dirty=true e patch gerado reflete as listas limpas.
    assert!(draft.remove_allowlist_entry(0));
    let patch = draft.build_patch();
    assert_eq!(patch.buffer_root, Some(PathBuf::from(r"E:\IzanagiBuffer")));
    assert_eq!(
        patch.allowlist,
        Some(vec![r"C:\Games\Hades\Hades.exe".to_string()])
    );

    // Deduplicação direta de listas de executáveis.
    let deduped = dedup_exe_list_case_insensitive(&[
        "  \"Game.exe\" ".into(),
        "game.EXE".into(),
        r"D:\Steam\App\Runner.exe".into(),
        "d:/steam/app/runner.exe".into(),
        "   ".into(),
    ]);
    assert_eq!(
        deduped,
        vec!["Game.exe".to_string(), r"D:\Steam\App\Runner.exe".to_string()]
    );

    // Quando dirty == false, atualização remota é aplicada normalmente.
    let mut clean_draft = SettingsDraft::from_config(
        initial,
        ShortcutBinding::default_mvp_bindings(),
        Vec::new(),
        0,
        10 * GB_DECIMAL,
    );
    let mut remote = AppConfig::default();
    remote.revision = 7;
    remote.buffer_root = PathBuf::from(r"E:\NovoBuffer");
    assert!(clean_draft.apply_remote_config_if_clean(
        remote,
        ShortcutBinding::default_mvp_bindings(),
        Vec::new(),
        512,
        40 * GB_DECIMAL,
    ));
    assert_eq!(clean_draft.config.revision, 7);
    assert_eq!(clean_draft.buffer_root_text, r"E:\NovoBuffer");
}

#[test]
fn tray_open_ui_debouncer_and_spawn_guard_prevent_duplicate_ui_instances() {
    let t0 = Instant::now();
    let mut debouncer = OpenUiDebouncer::new(Duration::from_millis(500));

    // Simula clique + duplo clique + soltura em 120 ms na bandeja: só o 1º passa.
    assert!(debouncer.allow(t0));
    assert!(!debouncer.allow(t0 + Duration::from_millis(20)));
    assert!(!debouncer.allow(t0 + Duration::from_millis(120)));
    assert!(!debouncer.allow(t0 + Duration::from_millis(499)));
    // Após a janela de debounce, novo clique é aceito.
    assert!(debouncer.allow(t0 + Duration::from_millis(500)));

    let mut guard = UiSpawnGuard::new(Duration::from_millis(750));
    // Primeiro pedido sem filho vivo -> SpawnNew.
    assert_eq!(guard.decide(false, t0), UiSpawnDecision::SpawnNew);
    // Enquanto filho está vivo -> sempre ReuseExisting, nunca SpawnNew.
    assert_eq!(
        guard.decide(true, t0 + Duration::from_millis(50)),
        UiSpawnDecision::ReuseExisting
    );
    assert_eq!(
        guard.decide(true, t0 + Duration::from_secs(10)),
        UiSpawnDecision::ReuseExisting
    );
    // Corrida rápida logo após spawn -> SkipDebounced.
    assert_eq!(
        guard.decide(false, t0 + Duration::from_millis(200)),
        UiSpawnDecision::SkipDebounced
    );
    // Após saída confirmada da UI, novo pedido pode abrir imediatamente.
    guard.mark_exited();
    assert_eq!(
        guard.decide(false, t0 + Duration::from_millis(250)),
        UiSpawnDecision::SpawnNew
    );
}
