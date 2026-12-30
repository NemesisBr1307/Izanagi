use izanagi_core::detect::{
    AuthorizationSource, DetectionDecision, DetectionRules, ForegroundWindowSnapshot, GameIdentity,
    ModuleProbeStatus, MonitorGeometry, ProcessRuntimeIdentity, RectPx, VetoReason,
    WindowStyleFlags,
};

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

