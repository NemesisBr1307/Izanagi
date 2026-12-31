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
            extended_style: 0,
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

    let open_rules = DetectionRules::new(false, false, &[], &[], &[]);
    assert!(matches!(
        open_rules.evaluate(&other_snap),
        DetectionDecision::Authorized { .. }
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
fn library_graphics_and_exclusions() {
    let rules = DetectionRules::new(false, false, &[], &[], &[]);
    let path = r"D:\SteamLibrary\steamapps\common\Battlefield 6\bf6.exe";
    let game = make_snapshot(
        path,
        "Battlefield 6",
        false,
        ModuleProbeStatus::AccessDenied,
        false,
    );
    assert!(matches!(
        rules.evaluate(&game),
        DetectionDecision::Authorized {
            source: AuthorizationSource::Automatic,
            ..
        }
    ));
    let custom = DetectionRules::new(
        false,
        false,
        &[],
        &[],
        &[izanagi_core::detect::CatalogGameRule::new(path, "Meu BF")],
    );
    assert!(
        matches!(custom.evaluate(&game),DetectionDecision::Authorized{identity,..} if identity.display_name=="Meu BF")
    );
    for exe in [
        "steamwebhelper.exe",
        "CrashReporter.exe",
        "Launcher.exe",
        "EasyAntiCheat.exe",
        "chrome.exe",
        "Code.exe",
        "vlc.exe",
        "electron.exe",
    ] {
        let child = make_snapshot(
            &format!(r"D:\XboxGames\Example\{exe}"),
            exe,
            true,
            ModuleProbeStatus::Loaded(vec!["dxgi.dll".into()]),
            false,
        );
        assert!(matches!(
            rules.evaluate(&child),
            DetectionDecision::Rejected(_)
        ));
    }
    let indie = make_snapshot(
        "indie.exe",
        "Indie",
        true,
        ModuleProbeStatus::Loaded(vec!["DXGI.DLL".into()]),
        false,
    );
    assert!(matches!(
        rules.evaluate(&indie),
        DetectionDecision::Authorized {
            source: AuthorizationSource::Automatic,
            ..
        }
    ));
}

#[test]
fn overlays_and_system_apps_do_not_become_games_via_graphics_or_catalog() {
    let rules = DetectionRules::new(false, false, &[], &[], &[]);
    for exe in [r"C:\Windows\System32\util.exe", r"C:\WINDOWS\SysWOW64\other.exe",
                "SnippingTool.exe", "ScreenClippingHost.exe", "Desktop Duck.exe",
                r"C:\Apps\Microsoft.ScreenSketch_10\capture.exe"] {
        let snap = make_snapshot(exe, "Overlay", true, ModuleProbeStatus::Loaded(vec!["dxgi.dll".into()]), true);
        assert!(matches!(rules.evaluate(&snap), DetectionDecision::Rejected(_)));
        let explicit = DetectionRules::new(false, false, &[exe.to_owned()], &[], &[]);
        assert!(matches!(explicit.evaluate(&snap), DetectionDecision::Authorized { .. }));
    }
    let mut pet = make_snapshot("pet.exe", "Pet", true, ModuleProbeStatus::Loaded(vec!["d3d11.dll".into()]), true);
    for style in [0x80, 0x0800_0000, 0x20, 0x0008_0000] {
        pet.style.extended_style = style;
        assert!(matches!(rules.evaluate(&pet), DetectionDecision::Rejected(_)));
    }
    pet.style.extended_style = 0;
    pet.client_rect = RectPx::from_size(200, 180);
    assert!(matches!(rules.evaluate(&pet), DetectionDecision::Rejected(_)));
}
