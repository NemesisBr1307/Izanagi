#![cfg(windows)]

use izanagi_core::engine::config::{AppConfig, AudioMixConfig};
use izanagi_core::engine::facade::{
    Command, CommandReply, EngineOptions, IzanagiEngine, NoopEventSink,
};
use izanagi_core::media::{
    inspect_exported_mp4, parse_and_verify_fragment_m4s, MultiRunStrategy,
};
use izanagi_core::store::{ExportDbState, ExportMode, ManagedBufferRoot, SegmentRecord, StoreIndex};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, SetForegroundWindow,
    SetWindowTextW, TranslateMessage, MSG, PM_REMOVE, WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW,
    WS_VISIBLE,
};

struct TempFixture {
    home: PathBuf,
}

impl TempFixture {
    fn new() -> Self {
        let id = izanagi_core::generate_request_key_hex().expect("hex id");
        let home = std::env::temp_dir().join(format!("izanagi-core-hw-{id}"));
        fs::create_dir_all(&home).expect("criar diretório temporário");
        Self { home }
    }

    fn db_path(&self) -> PathBuf {
        self.home.join("index.sqlite")
    }

    fn config_path(&self) -> PathBuf {
        self.home.join("config.json")
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

struct WindowGuard(HWND);

impl Drop for WindowGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

fn verify_mixed_and_editing_exports(
    handle: &izanagi_core::CoreHandle,
    db: &StoreIndex,
    config: &AppConfig,
    seg: &SegmentRecord,
) {
    let call_timeout = Duration::from_secs(15);
    for (mode, expected_tracks) in [(ExportMode::Mixed, 2usize), (ExportMode::Editing, 4usize)] {
        let path = config.export_root.join(format!("hw-{mode:?}.mp4"));
        let planned = match handle
            .call(
                Command::PlanExport {
                    session_id: seg.session_id,
                    game_name: "IzanagiHW".to_string(),
                    in_ms: seg.start_ms,
                    out_ms: seg.end_ms,
                    mode,
                    local_path: path.to_string_lossy().into_owned(),
                    strategy: MultiRunStrategy::SplitByRunNo,
                    request_key: None,
                    ttl_ms: None,
                },
                call_timeout,
            )
            .expect("PlanExport")
        {
            CommandReply::ExportPlanned(summary) => summary,
            other => panic!("resposta inesperada em PlanExport: {other:?}"),
        };

        let confirm = handle
            .call(
                Command::ConfirmExportPlan {
                    plan_id: planned.plan_id,
                    request_key: planned.request_key,
                    upload: false,
                },
                call_timeout,
            )
            .expect("ConfirmExportPlan");
        assert!(matches!(confirm, CommandReply::ExportPlanConfirmed { .. }));

        let exec = handle
            .call(
                Command::ExecuteExport {
                    export_id: planned.export_id,
                    strategy: MultiRunStrategy::SplitByRunNo,
                },
                call_timeout,
            )
            .expect("ExecuteExport");
        assert!(matches!(exec, CommandReply::ExportCompleted { .. }));

        let job = db
            .get_export_outcome(planned.export_id)
            .expect("get_export_outcome")
            .expect("job presente");
        assert_eq!(job.export.state, ExportDbState::LocalReady);

        let info = inspect_exported_mp4(&path).expect("inspect_exported_mp4");
        assert_eq!(info.top_level_boxes, [*b"ftyp", *b"moov", *b"mdat"]);
        assert!(info.moov_before_mdat && !info.has_uuid_box && info.movie_duration > 0);
        assert_eq!(info.tracks.len(), expected_tracks);
        assert!(info.tracks.iter().all(|t| t.sample_count > 0
            && t.uses_co64
            && t.co64_entry_count > 0
            && t.sample_payload_sha256s.len() == t.sample_count as usize));
        assert!(db
            .get_export_pinned_segment_ids(planned.export_id)
            .expect("pins")
            .is_empty());
    }
}

#[test]
#[ignore = "Requer desktop interativo, WGC, GPU D3D11, MFT AVC hardware e 4 AAC"]
fn wgc_nv12_hardware_avc_quad_aac_wic_and_fast_start() {
    let f = TempFixture::new();
    let config = AppConfig {
        buffer_root: f.home.join("buffer"),
        export_root: f.home.join("clips"),
        allowlist: vec![std::env::current_exe()
            .expect("current_exe")
            .to_string_lossy()
            .into_owned()],
        strict_mode: true,
        auto_record_on_start: true,
        allow_software_h264: false,
        audio: AudioMixConfig {
            discord_muted: true,
            microphone_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    fs::create_dir_all(&config.export_root).expect("criar export_root");
    config
        .save_atomic(&f.config_path())
        .expect("salvar config.json");

    let managed_root = ManagedBufferRoot::initialize(&config.buffer_root, None)
        .expect("inicializar ManagedBufferRoot");

    let opts = EngineOptions {
        config_path: Some(f.config_path()),
        home_dir: Some(f.home.clone()),
        db_path: Some(f.db_path()),
        managed_root: Some(managed_root.clone()),
        initial_config: Some(config.clone()),
        enable_native_capture: true,
        ..Default::default()
    };
    let engine = IzanagiEngine::start(opts, Arc::new(NoopEventSink)).expect("iniciar motor");
    let handle = engine.handle();

    let window = WindowGuard(unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            w!("STATIC"),
            w!("Izanagi HW Smoke"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            30,
            30,
            960,
            540,
            None,
            None,
            None,
            None,
        )
        .expect("criar janela sintética")
    });
    unsafe {
        let _ = SetForegroundWindow(window.0);
    }

    let db = StoreIndex::open(&f.db_path()).expect("abrir StoreIndex");
    let start = Instant::now();
    let seg = loop {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            SetWindowTextW(
                window.0,
                &HSTRING::from(format!("Izanagi HW {}", start.elapsed().as_millis())),
            )
            .expect("SetWindowTextW");
        }
        if start.elapsed() > Duration::from_secs(30) {
            panic!("sem segmento publicado em 30s: {:?}", handle.snapshot());
        }
        if let Some(row) = db
            .query_timeline_page(0, i64::MAX, None, 1)
            .expect("query_timeline_page")
            .items
            .pop()
        {
            break row.segment;
        }
        thread::sleep(Duration::from_millis(30));
    };

    let bytes =
        fs::read(managed_root.resolve_safe_rel_path(&seg.rel_path).unwrap()).expect("ler m4s");
    let verified = parse_and_verify_fragment_m4s(&bytes).expect("validar fragmento");
    assert_eq!(verified.tracks.len(), 5);
    assert!(verified
        .tracks
        .iter()
        .all(|t| t.sample_count > 0 && t.total_payload_bytes > 0));
    assert!(verified.tracks[0].first_sample_is_sync);

    let thumbs = db
        .list_thumbnails_in_range(seg.session_id, 0, seg.end_ms, None, 128)
        .expect("list_thumbnails")
        .0;
    assert!(!thumbs.is_empty());
    for t in thumbs {
        let jpg = fs::read(managed_root.resolve_safe_rel_path(&t.rel_path).unwrap())
            .expect("ler jpeg");
        let img = image::load_from_memory_with_format(&jpg, image::ImageFormat::Jpeg)
            .expect("decodificar jpeg");
        assert_eq!((img.width(), img.height()), (320, 180));
    }

    let _ = handle.call(
        Command::SetRecordingActive { active: false },
        Duration::from_secs(5),
    );
    drop(window);

    verify_mixed_and_editing_exports(&handle, &db, &config, &seg);
    let _report = engine.shutdown().expect("shutdown limpo");
    StoreIndex::open(&f.db_path())
        .expect("reabrir index.sqlite")
        .quick_check()
        .expect("SQLite quick_check íntegro");
}
