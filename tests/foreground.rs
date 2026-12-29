use izanagi::capture::{
    compute_sparse_sample_points, is_bgra_sample_all_zero, is_wgc_yellow_border_mandatory,
    plan_gpu_bgra_to_nv12, CaptureError, CaptureHealthAction, CaptureHealthMonitor,
    CapturePauseTrigger, CropRect, WgcCaptureConfig, WgcWindowCapturer, WindowDisplayAffinityKind,
    WindowHealthProbe, WindowHealthSnapshot, DEFAULT_HUNG_TOLERANCE_MS,
    WDA_EXCLUDEFROMCAPTURE_RAW, WDA_MONITOR_RAW, WDA_NONE_RAW, WINDOW_UNAVAILABLE_DIAGNOSTIC,
};
use izanagi::daemon::{
    ActorEffect, AppConfig, BreakReason, CaptureReadiness, Clock, DaemonActor, DaemonEvent,
    DaemonState, FakeClock, MediaFaultKind, PauseReason,
};
use izanagi::detect::{
    CatalogGameRule, ForegroundWindowSnapshot, GameIdentity, ModuleProbeStatus, MonitorGeometry,
    ProcessRuntimeIdentity, RectPx, WindowStyleFlags,
};
use izanagi::ipc::IpcRouter;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const BASE_UTC_MS: i64 = 1_740_000_000_000;

struct FakeWindowProbe {
    snapshot: RefCell<WindowHealthSnapshot>,
}

impl FakeWindowProbe {
    fn new(snapshot: WindowHealthSnapshot) -> Self {
        Self {
            snapshot: RefCell::new(snapshot),
        }
    }

    fn set(&self, snapshot: WindowHealthSnapshot) {
        *self.snapshot.borrow_mut() = snapshot;
    }
}

impl WindowHealthProbe for FakeWindowProbe {
    fn probe_window(&self, _hwnd: u64) -> WindowHealthSnapshot {
        *self.snapshot.borrow()
    }
}

fn make_config() -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.buffer_root = PathBuf::from("C:\\IzanagiTest\\Buffer");
    cfg.export_root = PathBuf::from("C:\\IzanagiTest\\Clips");
    cfg.known_catalog = vec![CatalogGameRule::new(
        "C:\\Games\\GameA\\game_a.exe",
        "Game A",
    )];
    cfg.normalize();
    cfg
}

fn game_a_snapshot(hwnd: u64) -> ForegroundWindowSnapshot {
    ForegroundWindowSnapshot {
        runtime: ProcessRuntimeIdentity {
            hwnd,
            pid: 4242,
            process_creation_time_100ns: 123_456_789,
        },
        persistent_identity: Some(GameIdentity::from_exe_path(
            "C:\\Games\\GameA\\game_a.exe",
            "Game A",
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

fn browser_snapshot() -> ForegroundWindowSnapshot {
    ForegroundWindowSnapshot {
        runtime: ProcessRuntimeIdentity {
            hwnd: 9999,
            pid: 9000,
            process_creation_time_100ns: 55_000,
        },
        persistent_identity: Some(GameIdentity::from_exe_path(
            "C:\\Program Files\\Mozilla Firefox\\firefox.exe",
            "Firefox",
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
    snap: &ForegroundWindowSnapshot,
) -> (u64, u64) {
    actor.handle(DaemonEvent::Arm);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    clock.advance_ms(750);
    let effects = actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(effects
        .iter()
        .any(|e| matches!(e, ActorEffect::StartSession { .. })));

    let active = actor
        .active_session()
        .expect("Game A deve estar em Recording(A)");
    (active.session_id, active.generation)
}

#[test]
fn hung_window_reconciliation_pauses_in_paused_a_after_tolerance_without_losing_session() {
    let clock = Arc::new(FakeClock::new_10mhz(BASE_UTC_MS));
    let mut actor = DaemonActor::new(clock.clone(), make_config()).expect("criar ator");
    let hwnd = 0x1001_u64;
    let snap_a = game_a_snapshot(hwnd);
    let (session_id, first_gen) = start_recording_game_a(&mut actor, &clock, &snap_a);

    let mut monitor = CaptureHealthMonitor::with_defaults(hwnd, clock.now_monotonic_ms());
    assert_eq!(monitor.hung_tolerance_ms(), DEFAULT_HUNG_TOLERANCE_MS);

    let probe = FakeWindowProbe::new(WindowHealthSnapshot::healthy());

    // Quadros iniciais normais (não zerados) chegam regularmente.
    clock.advance_ms(1_000);
    assert!(monitor
        .on_frame_arrived(clock.now_monotonic_ms(), Some(false))
        .is_none());
    assert!(monitor
        .reconcile_1s(clock.now_monotonic_ms(), &probe)
        .is_none());

    // O jogo congela: IsHungAppWindow(hwnd) == true e nenhum FrameArrived chega.
    probe.set(WindowHealthSnapshot {
        window_valid: true,
        is_hung: true,
        display_affinity: WindowDisplayAffinityKind::None,
    });

    // Primeiro tick (t+0 do hung): marca início do congelamento.
    clock.advance_ms(1_000);
    assert!(monitor
        .reconcile_1s(clock.now_monotonic_ms(), &probe)
        .is_none());

    // Durante 19 s de congelamento (< 20 s de tolerância), mantém gravação sem falso positivo.
    for _ in 0..19 {
        clock.advance_ms(1_000);
        let action = monitor.reconcile_1s(clock.now_monotonic_ms(), &probe);
        assert!(
            action.is_none(),
            "não deve pausar antes de atingir a tolerância de janela congelada"
        );
        assert!(matches!(actor.state(), DaemonState::Recording(_)));
    }

    // No 20º segundo de congelamento contínuo sem FrameArrived: pausa em Paused(A).
    clock.advance_ms(1_000);
    let action = monitor
        .reconcile_1s(clock.now_monotonic_ms(), &probe)
        .expect("deve disparar pausa automática por jogo congelado");

    assert!(matches!(
        action,
        CaptureHealthAction::PauseFrozenWindow {
            elapsed_ms,
            tolerance_ms
        } if elapsed_ms >= DEFAULT_HUNG_TOLERANCE_MS && tolerance_ms == DEFAULT_HUNG_TOLERANCE_MS
    ));
    assert!(monitor.is_paused_for_hung());

    let effects = actor.handle(action.to_daemon_event());
    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::InvalidateGeneration {
            session_id: sid,
            generation: g,
            reason: PauseReason::SourceLost,
        } if *sid == session_id && *g == first_gen
    )));
    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::SealSafeSegment {
            session_id: sid,
            reason: PauseReason::SourceLost,
            ..
        } if *sid == session_id
    )));

    let paused = actor
        .paused_session()
        .expect("sessão deve transitar para Paused(A) preservando o buffer circular");
    assert_eq!(paused.session_id, session_id);
    assert_eq!(paused.pause_reason, PauseReason::SourceLost);

    // Quando o jogo volta a responder, retoma a MESMA sessão com novo run_no e nova geração.
    probe.set(WindowHealthSnapshot::healthy());
    clock.advance_ms(2_000);
    let resume_effects = actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap_a.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(resume_effects.iter().any(|e| matches!(
        e,
        ActorEffect::ResumeSession {
            session_id: sid,
            run_no: 1,
            break_reason: BreakReason::Loss,
            ..
        } if *sid == session_id
    )));

    let resumed = actor
        .active_session()
        .expect("sessão deve retomar em Recording(A)");
    assert_eq!(resumed.session_id, session_id);
    assert_eq!(resumed.run_no, 1);
    assert!(resumed.generation > first_gen);
    monitor.reset_for_resume(hwnd, clock.now_monotonic_ms());
    assert!(!monitor.is_paused_for_hung());
}

#[test]
fn display_affinity_triggers_window_unavailable_diagnostic_and_pauses_actor() {
    let clock = Arc::new(FakeClock::new_10mhz(BASE_UTC_MS));
    let mut actor = DaemonActor::new(clock.clone(), make_config()).expect("criar ator");
    let hwnd = 0x2002_u64;
    let snap_a = game_a_snapshot(hwnd);
    let (session_id, _) = start_recording_game_a(&mut actor, &clock, &snap_a);

    assert_eq!(
        WindowDisplayAffinityKind::from_raw(WDA_NONE_RAW),
        WindowDisplayAffinityKind::None
    );
    assert!(!WindowDisplayAffinityKind::None.is_capture_blocked());
    assert_eq!(
        WindowDisplayAffinityKind::from_raw(WDA_MONITOR_RAW),
        WindowDisplayAffinityKind::MonitorOnly
    );
    assert!(WindowDisplayAffinityKind::MonitorOnly.is_capture_blocked());
    assert_eq!(
        WindowDisplayAffinityKind::from_raw(WDA_EXCLUDEFROMCAPTURE_RAW),
        WindowDisplayAffinityKind::ExcludeFromCapture
    );
    assert!(WindowDisplayAffinityKind::ExcludeFromCapture.is_capture_blocked());

    let mut monitor = CaptureHealthMonitor::with_defaults(hwnd, clock.now_monotonic_ms());
    let probe = FakeWindowProbe::new(WindowHealthSnapshot {
        window_valid: true,
        is_hung: false,
        display_affinity: WindowDisplayAffinityKind::ExcludeFromCapture,
    });

    clock.advance_ms(1_000);
    let action = monitor
        .reconcile_1s(clock.now_monotonic_ms(), &probe)
        .expect("WDA_EXCLUDEFROMCAPTURE deve disparar diagnóstico imediato");

    assert_eq!(action.diagnostic_message(), Some(WINDOW_UNAVAILABLE_DIAGNOSTIC));
    assert_eq!(monitor.active_diagnostic(), Some(WINDOW_UNAVAILABLE_DIAGNOSTIC));
    assert!(matches!(
        action,
        CaptureHealthAction::PauseWindowUnavailable {
            diagnostic: WINDOW_UNAVAILABLE_DIAGNOSTIC,
            trigger: CapturePauseTrigger::ProtectedDisplayAffinity {
                affinity: WindowDisplayAffinityKind::ExcludeFromCapture
            },
        }
    ));

    let effects = actor.handle(action.to_daemon_event());
    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::Fault {
            session_id: Some(sid),
            kind: MediaFaultKind::ProtectedContent,
        } if *sid == session_id
    )));

    let paused = actor
        .paused_session()
        .expect("afinidade protegida deve pausar em Paused(A)");
    assert_eq!(paused.session_id, session_id);
    assert_eq!(paused.pause_reason, PauseReason::ProtectedContent);

    // Reflete o diagnóstico no snapshot IPC consumido pelo shell `--ui`.
    let router = IpcRouter::new(
        "token-b5-test",
        None,
        clock.clone(),
        Arc::new(AtomicBool::new(false)),
    );
    router.set_capture_diagnostic(
        action.diagnostic_message().map(ToOwned::to_owned),
    );
    let status = router.status_snapshot().expect("snapshot IPC");
    assert_eq!(
        status.capture_diagnostic.as_deref(),
        Some(WINDOW_UNAVAILABLE_DIAGNOSTIC)
    );
}

#[test]
fn sparse_initial_zero_frames_detect_silent_anticheat_block_and_disarm_on_real_frame() {
    let clock = Arc::new(FakeClock::new_10mhz(BASE_UTC_MS));
    let mut actor = DaemonActor::new(clock.clone(), make_config()).expect("criar ator");
    let hwnd = 0x3003_u64;
    let snap_a = game_a_snapshot(hwnd);
    let (session_id, _) = start_recording_game_a(&mut actor, &clock, &snap_a);

    // Cenário 1: anti-cheat retorna 5 quadros iniciais 100% zerados silenciosamente sem erro WinRT.
    let mut monitor = CaptureHealthMonitor::new(hwnd, clock.now_monotonic_ms(), 20_000, 5);
    assert!(monitor.should_sample_initial_frame());

    let pts = compute_sparse_sample_points(1920, 1080, 16);
    assert_eq!(pts.len(), 16);
    let zero_sample = vec![0u8; pts.len() * 4];
    assert!(is_bgra_sample_all_zero(&zero_sample));

    for i in 1..=4 {
        clock.advance_ms(16);
        assert!(
            monitor
                .on_frame_arrived(
                    clock.now_monotonic_ms(),
                    Some(is_bgra_sample_all_zero(&zero_sample))
                )
                .is_none(),
            "não deve disparar antes do 5º quadro zerado (frame {i})"
        );
        assert!(monitor.should_sample_initial_frame());
    }

    clock.advance_ms(16);
    let action = monitor
        .on_frame_arrived(
            clock.now_monotonic_ms(),
            Some(is_bgra_sample_all_zero(&zero_sample)),
        )
        .expect("5º quadro inicial 100% zerado deve disparar Janela indisponível");

    assert_eq!(action.diagnostic_message(), Some(WINDOW_UNAVAILABLE_DIAGNOSTIC));
    assert!(matches!(
        action,
        CaptureHealthAction::PauseWindowUnavailable {
            diagnostic: WINDOW_UNAVAILABLE_DIAGNOSTIC,
            trigger: CapturePauseTrigger::SilentZeroFrames {
                consecutive_zero_frames: 5
            },
        }
    ));

    let effects = actor.handle(action.to_daemon_event());
    assert!(effects.iter().any(|e| matches!(
        e,
        ActorEffect::Fault {
            session_id: Some(sid),
            kind: MediaFaultKind::ProtectedContent,
        } if *sid == session_id
    )));
    assert_eq!(
        actor.paused_session().map(|p| p.pause_reason),
        Some(PauseReason::ProtectedContent)
    );

    // Cenário 2: tela preta opaca legítima (A=255) no 2º quadro desarma o detector permanentemente.
    let mut normal_monitor = CaptureHealthMonitor::new(hwnd, clock.now_monotonic_ms(), 20_000, 5);
    assert!(normal_monitor
        .on_frame_arrived(clock.now_monotonic_ms(), Some(true))
        .is_none());
    let mut opaque_black_loading = vec![0u8; 64];
    for px in opaque_black_loading.chunks_exact_mut(4) {
        px[3] = 255; // canal alfa opaco legítimo
    }
    assert!(!is_bgra_sample_all_zero(&opaque_black_loading));

    clock.advance_ms(16);
    assert!(normal_monitor
        .on_frame_arrived(
            clock.now_monotonic_ms(),
            Some(is_bgra_sample_all_zero(&opaque_black_loading)),
        )
        .is_none());
    assert!(
        !normal_monitor.should_sample_initial_frame(),
        "após observar quadro válido, detector inicial deve desarmar para custo zero em regime"
    );
}

#[test]
fn dynamic_gpu_crop_clamps_to_actual_texture_dimensions_across_resizes() {
    // 1. Ultrawide 3440x1440 (21:9) -> recorte centralizado 16:9 (2560x1440) -> saída 1920x1080.
    let uw = plan_gpu_bgra_to_nv12(3440, 1440, 3440, 1440, true, 1920, 1080)
        .expect("plano ultrawide 3440x1440");
    assert_eq!(
        uw.src_crop,
        CropRect {
            x: 440,
            y: 0,
            width: 2560,
            height: 1440,
        }
    );
    assert_eq!((uw.output_width, uw.output_height), (1920, 1080));

    // 2. Redimensionamento abrupto onde content_size ainda reporta 3440x1440, mas a textura real
    //    do pool tem 1600x900: o RECT deve ser limitado estritamente aos limites da textura real.
    let shrunk_tex = plan_gpu_bgra_to_nv12(1600, 900, 3440, 1440, true, 1920, 1080)
        .expect("plano limitado à textura real 1600x900");
    assert!(shrunk_tex.src_crop.x + shrunk_tex.src_crop.width <= 1600);
    assert!(shrunk_tex.src_crop.y + shrunk_tex.src_crop.height <= 900);
    assert_eq!(shrunk_tex.src_crop.x % 2, 0);
    assert_eq!(shrunk_tex.src_crop.y % 2, 0);
    assert_eq!(shrunk_tex.src_crop.width % 2, 0);
    assert_eq!(shrunk_tex.src_crop.height % 2, 0);
    assert_eq!((shrunk_tex.output_width, shrunk_tex.output_height), (1600, 900));

    // 3. Textura antiga maior (3440x1440) com content_size reduzido e ímpar (2561x1081):
    //    recorte centralizado sobre a área útil, alinhado a pares para NV12.
    let odd_resize = plan_gpu_bgra_to_nv12(3440, 1440, 2561, 1081, true, 1920, 1080)
        .expect("plano com dimensões ímpares");
    assert!(odd_resize.src_crop.x + odd_resize.src_crop.width <= 2560);
    assert!(odd_resize.src_crop.y + odd_resize.src_crop.height <= 1080);
    assert_eq!(odd_resize.src_crop.x % 2, 0);
    assert_eq!(odd_resize.src_crop.width % 2, 0);
    assert_eq!(odd_resize.src_crop.height % 2, 0);
    assert_eq!(odd_resize.output_width % 2, 0);
    assert_eq!(odd_resize.output_height % 2, 0);

    // 4. Super-ultrawide 5120x1440 (32:9) -> recorte 16:9 centralizado (x=1280, w=2560).
    let suw = plan_gpu_bgra_to_nv12(5120, 1440, 5120, 1440, true, 1920, 1080)
        .expect("plano super-ultrawide 5120x1440");
    assert_eq!(
        suw.src_crop,
        CropRect {
            x: 1280,
            y: 0,
            width: 2560,
            height: 1440,
        }
    );
    assert_eq!((suw.output_width, suw.output_height), (1920, 1080));

    // 5. Recorte ultrawide desativado: mantém toda a superfície válida dentro de 1920x1080.
    let no_crop = plan_gpu_bgra_to_nv12(3440, 1440, 3440, 1440, false, 1920, 1080)
        .expect("plano sem crop 16:9");
    assert_eq!(
        no_crop.src_crop,
        CropRect {
            x: 0,
            y: 0,
            width: 3440,
            height: 1440,
        }
    );
    assert!(no_crop.output_width <= 1920 && no_crop.output_height <= 1080);
    assert_eq!(no_crop.output_width % 2, 0);
    assert_eq!(no_crop.output_height % 2, 0);

    // 6. Janela degenerada/minimizada (< 2 px) retorna None em vez de gerar RECT inválido.
    assert!(plan_gpu_bgra_to_nv12(1, 720, 1, 720, true, 1920, 1080).is_none());
    assert!(plan_gpu_bgra_to_nv12(1920, 0, 1920, 0, true, 1920, 1080).is_none());
}

#[test]
fn windows10_yellow_border_signaling_and_null_hwnd_refusal_without_monitor_fallback() {
    // Windows 10 consumer builds (< 20348) impõem borda amarela obrigatória no WGC.
    assert!(is_wgc_yellow_border_mandatory(10, 18_362));
    assert!(is_wgc_yellow_border_mandatory(10, 19_041));
    assert!(is_wgc_yellow_border_mandatory(10, 19_045));

    // Windows Server 2022 (20348) e Windows 11 (>= 22000) suportam SetIsBorderRequired(false).
    assert!(!is_wgc_yellow_border_mandatory(10, 20_348));
    assert!(!is_wgc_yellow_border_mandatory(10, 22_000));
    assert!(!is_wgc_yellow_border_mandatory(10, 22_621));
    assert!(!is_wgc_yellow_border_mandatory(10, 26_100));
    assert!(!is_wgc_yellow_border_mandatory(10, 0));

    // Capabilities serializa o campo de borda amarela do Windows 10.
    let caps = izanagi::probe_capabilities();
    let json = serde_json::to_string(&caps).expect("serializar Capabilities");
    assert!(json.contains("wgc_yellow_border_mandatory"));

    // Roteador IPC propaga o sinalizador para o shell `--ui`.
    let clock = Arc::new(FakeClock::new_10mhz(BASE_UTC_MS));
    let router = IpcRouter::new(
        "token-win10-border",
        None,
        clock,
        Arc::new(AtomicBool::new(false)),
    );
    router.set_wgc_yellow_border_mandatory(true);
    let snap = router.status_snapshot().expect("snapshot IPC");
    assert!(snap.wgc_yellow_border_mandatory);

    // Captura exclusiva por janela recusa HWND nulo sem nunca migrar para monitor.
    let err = match WgcWindowCapturer::start(WgcCaptureConfig::for_window(0)) {
        Ok(_) => panic!("HWND nulo nunca pode iniciar captura ou migrar para monitor"),
        Err(e) => e,
    };
    #[cfg(windows)]
    assert!(matches!(err, CaptureError::WgcUnavailable(_)));
    #[cfg(not(windows))]
    assert!(matches!(err, CaptureError::UnsupportedPlatform));
}

#[test]
fn alt_tab_preserves_active_session_and_resets_capture_health_on_return() {
    let clock = Arc::new(FakeClock::new_10mhz(BASE_UTC_MS));
    let mut cfg = make_config();
    cfg.pause_on_focus_loss = true;
    let mut actor = DaemonActor::new(clock.clone(), cfg).expect("criar ator");
    let hwnd = 0x4004_u64;
    let snap_a = game_a_snapshot(hwnd);
    let (session_id, gen1) = start_recording_game_a(&mut actor, &clock, &snap_a);

    let mut monitor = CaptureHealthMonitor::with_defaults(hwnd, clock.now_monotonic_ms());
    assert!(monitor
        .on_frame_arrived(clock.now_monotonic_ms(), Some(false))
        .is_none());

    // Alt+Tab para o navegador: pausa em Paused(A) preservando a sessão.
    clock.advance_ms(500);
    let pause_effects = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: browser_snapshot(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(pause_effects.iter().any(|e| matches!(
        e,
        ActorEffect::InvalidateGeneration {
            session_id: sid,
            generation: g,
            reason: PauseReason::FocusLost,
        } if *sid == session_id && *g == gen1
    )));
    assert_eq!(actor.paused_session().map(|p| p.session_id), Some(session_id));

    // Retorno para Game A: retoma a MESMA sessão sem perder histórico e reativa monitor.
    clock.advance_ms(3_000);
    let resume_effects = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap_a,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(resume_effects.iter().any(|e| matches!(
        e,
        ActorEffect::ResumeSession {
            session_id: sid,
            run_no: 1,
            break_reason: BreakReason::Focus,
            ..
        } if *sid == session_id
    )));

    monitor.reset_for_resume(hwnd, clock.now_monotonic_ms());
    assert!(monitor.should_sample_initial_frame());
    assert!(!monitor.is_paused_for_hung());
    assert!(!monitor.is_paused_for_unavailable());
}

#[cfg(windows)]
#[test]
#[ignore = "requer GPU real Windows D3D11 (executar isoladamente no B10)"]
fn hardware_d3d11_video_processor_converts_bgra_to_nv12_with_ultrawide_crop_and_resize() {
    use izanagi::capture::D3D11VideoProcessorPipeline;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
    };

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .expect("criar D3D11 device de hardware");
    }
    let device = device.expect("device");
    let context = context.expect("context");
    let mut pipeline =
        D3D11VideoProcessorPipeline::new(device.clone(), context).expect("criar VideoProcessor");

    // 1) Textura ultrawide 3440x1440 BGRA -> NV12 1920x1080 com recorte 16:9 centralizado.
    let make_bgra = |w: u32, h: u32| -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .expect("criar textura BGRA");
        }
        tex.expect("textura BGRA")
    };

    let tex_uw = make_bgra(3440, 1440);
    let converted = pipeline
        .convert_bgra_to_nv12(&tex_uw, 3440, 1440, true, 1920, 1080)
        .expect("VideoProcessorBlt ultrawide")
        .expect("quadro NV12 produzido");

    let mut out_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        converted.nv12_texture.GetDesc(&mut out_desc);
    }
    assert_eq!(out_desc.Format, DXGI_FORMAT_NV12);
    assert_eq!((out_desc.Width, out_desc.Height), (1920, 1080));
    let crop = converted.plan.src_crop;
    assert_eq!((crop.x, crop.y, crop.width, crop.height), (440, 0, 2560, 1440));

    // Outra superfície do pool com as mesmas dimensões percorre o caminho em regime contínuo.
    let next = pipeline
        .convert_bgra_to_nv12(&make_bgra(3440, 1440), 3440, 1440, true, 1920, 1080)
        .expect("converter a segunda superfície BGRA")
        .expect("segundo quadro NV12");
    assert_eq!(next.plan, converted.plan);

    // 2) Simula redimensionamento para 1280x720 com content_size antigo (3440x1440) -> clamping seguro.
    let tex_small = make_bgra(1280, 720);
    let converted_small = pipeline
        .convert_bgra_to_nv12(&tex_small, 3440, 1440, true, 1920, 1080)
        .expect("VideoProcessorBlt após resize")
        .expect("quadro NV12 após resize");
    let mut small_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        converted_small.nv12_texture.GetDesc(&mut small_desc);
    }
    assert_eq!(small_desc.Format, DXGI_FORMAT_NV12);
    assert_eq!((small_desc.Width, small_desc.Height), (1280, 720));
    assert_eq!(converted_small.plan.src_crop.x, 0);
    assert_eq!(converted_small.plan.src_crop.width, 1280);
}

#[cfg(windows)]
#[test]
#[ignore = "requer sessão gráfica interativa Windows com janela em foco (executar no B10)"]
fn hardware_wgc_window_capture_live_smoke() {
    use std::time::Duration;
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let hwnd = unsafe { GetForegroundWindow() };
    assert!(!hwnd.0.is_null(), "nenhuma janela em foco encontrada");

    let mut capturer =
        WgcWindowCapturer::start(WgcCaptureConfig::for_window(hwnd.0 as usize as u64))
            .expect("iniciar WGC na janela em foco");

    let event = capturer
        .events()
        .recv_timeout(Duration::from_secs(3))
        .expect("receber primeiro evento WGC em 3 s");

    match event {
        izanagi::capture::WgcCaptureEvent::Frame(frame) => {
            assert!(frame.meta.output_width >= 2);
            assert!(frame.meta.output_height >= 2);
            assert_eq!(frame.meta.output_width % 2, 0);
            assert_eq!(frame.meta.output_height % 2, 0);
        }
        izanagi::capture::WgcCaptureEvent::WindowUnavailable { diagnostic, .. } => {
            assert_eq!(diagnostic, WINDOW_UNAVAILABLE_DIAGNOSTIC);
        }
        other => panic!("evento inesperado durante smoke test WGC: {:?}", std::mem::discriminant(&other)),
    }

    capturer.stop();
}
