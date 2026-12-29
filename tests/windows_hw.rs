#![cfg(windows)]
use izanagi::{
    daemon::{run_daemon, AppConfig, DaemonRunConfig},
    ipc::{
        pipe::NamedPipeClient,
        protocol::{IpcCommand as Cmd, IpcResponsePayload as Reply},
    },
    media::{
        fragment::parse_and_verify_fragment_m4s,
        remux::{inspect_exported_mp4, MultiRunStrategy},
    },
    store::{ExportDbState, ExportMode, ManagedBufferRoot, StoreIndex},
};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, HSTRING},
    Win32::{Foundation::HWND, UI::WindowsAndMessaging::*},
};

struct Fixture {
    home: PathBuf,
    pipe: String,
    token: String,
}
impl Fixture {
    fn new() -> Self {
        let id = izanagi::generate_request_key_hex().unwrap();
        let home = std::env::temp_dir().join(format!("izanagi-b10-{id}"));
        fs::create_dir(&home).unwrap();
        Self {
            home,
            pipe: format!(r"\\.\pipe\izanagi-v1-{id}"),
            token: izanagi::generate_request_key_hex().unwrap(),
        }
    }
    fn db(&self) -> PathBuf {
        self.home.join("index.sqlite")
    }
    fn connect(&self) -> NamedPipeClient {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match NamedPipeClient::connect_and_authenticate(
                &self.pipe,
                &self.token,
                Duration::from_secs(2),
            ) {
                Ok(c) => return c,
                Err(e) => {
                    assert!(Instant::now() < deadline, "daemon: {e}");
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn daemon_reopens_index_and_serves_pipe_without_arming() {
    let f = Fixture::new();
    for attempt in 0..2 {
        let mut cfg = DaemonRunConfig::default_with_token(f.token.clone());
        cfg.bind_ui_pid = false;
        cfg.pipe_name = f.pipe.clone();
        cfg.db_path = Some(f.db());
        cfg.enable_tray = false;
        cfg.enable_shortcuts = false;
        let daemon = thread::spawn(move || run_daemon(cfg));
        let mut c = f.connect();
        let Reply::Status(s) = c.send_command(Cmd::GetStatus).unwrap().payload else {
            panic!("status")
        };
        assert!(!s.recording_active);
        if attempt == 0 {
            let config = AppConfig::load_from_file(&f.home.join("config.json")).unwrap();
            let root = ManagedBufferRoot::open_existing(
                &config
                    .buffer_root
                    .join("IzanagiBuffer")
                    .join(fs::read_to_string(f.home.join("buffer-id")).unwrap()),
            )
            .unwrap();
            let mut db = StoreIndex::open(&f.db()).unwrap();
            let seg = publish_fixture(&mut db, &root);
            check_exports(&mut c, &db, &config, &seg);
        } else {
            let db = StoreIndex::open(&f.db()).unwrap();
            assert_eq!(db.count_exports().unwrap(), 2);
            assert!(db.list_active_pins().unwrap().is_empty());
        }
        assert!(matches!(
            c.send_command(Cmd::ShutdownDaemon { allow_exit: true })
                .unwrap()
                .payload,
            Reply::ShutdownAccepted
        ));
        drop(c);
        daemon.join().unwrap().unwrap();
        StoreIndex::open(&f.db()).unwrap().quick_check().unwrap();
    }
}

fn publish_fixture(db: &mut StoreIndex, root: &ManagedBufferRoot) -> izanagi::store::SegmentRecord {
    use izanagi::{
        daemon::{BreakReason, Clock, SystemClock},
        media::{fragment::build_synthetic_fragment_tracks, init::InitSegmentConfig},
        store::{NewSessionParams, PublishFragmentRequest, SegmentWriter},
    };
    let clock = SystemClock::new();
    let start = clock.now_utc_ms() - 2000;
    let init = InitSegmentConfig::synthetic(1280, 720);
    let game = db.upsert_game("fixture.exe", "B10").unwrap();
    let session_id = db
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: root.dir_string(),
            init_path: "s000001/init.mp4".into(),
            init_bytes: 0,
            started_utc_ms: start,
            qpc_origin: clock.now_qpc(),
            qpc_frequency: clock.qpc_frequency(),
            width: init.width,
            height: init.height,
            config_hash: init.compute_config_hash_hex(),
        })
        .unwrap()
        .session_id;
    let writer = SegmentWriter::new();
    writer
        .write_session_init(db, session_id, root, &init)
        .unwrap();
    let segment = writer
        .write_and_publish_fragment(
            db,
            root,
            &PublishFragmentRequest {
                session_id,
                seq: 1,
                run_no: 1,
                break_reason: BreakReason::Initial,
                start_ms: 0,
                end_ms: 2000,
                start_utc_ms: start,
                end_utc_ms: start + 2000,
                source_mask: 7,
                audio_trims: Default::default(),
                config_hash_sha256: init.compute_config_hash_bytes(),
                tracks: build_synthetic_fragment_tracks(0, 0, 2000, 4096),
                thumbnails: vec![],
                awaiting_tail_export_ids: vec![],
            },
        )
        .unwrap();
    db.get_segment(segment.segment_id).unwrap().unwrap()
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
struct Window(HWND);
impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

#[test]
#[ignore = "Requer desktop interativo, WGC, GPU D3D11, MFT AVC hardware e 4 AAC"]
fn wgc_nv12_hardware_avc_quad_aac_wic_and_fast_start() {
    let f = Fixture::new();
    let config = AppConfig {
        buffer_root: f.home.join("buffer"),
        export_root: f.home.join("clips"),
        allowlist: vec![std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned()],
        strict_mode: true,
        auto_record_on_start: true,
        allow_software_h264: false,
        // Não abrir clientes de áudio de terceiros durante o smoke da janela sintética.
        audio: izanagi::daemon::AudioMixConfig {
            discord_muted: true,
            microphone_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    config.save_atomic(&f.home.join("config.json")).unwrap();
    let mut daemon = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_izanagi"))
            .args(["--daemon", "--pipe", &f.pipe, "--auth-stdin", "--db"])
            .arg(f.db())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    daemon
        .0
        .stdin
        .take()
        .unwrap()
        .write_all(f.token.as_bytes())
        .unwrap();
    let mut ipc = f.connect();
    // Só o processo deste teste é autorizado. Não capturar a janela de outro usuário.
    let window = Window(unsafe {
        CreateWindowExW(
            WS_EX_APPWINDOW,
            w!("STATIC"),
            w!("Izanagi B10"),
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
        .unwrap()
    });
    unsafe {
        let _ = SetForegroundWindow(window.0);
    }
    let db = StoreIndex::open(&f.db()).unwrap();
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
                &HSTRING::from(format!("B10 {}", start.elapsed().as_millis())),
            )
            .unwrap();
        }
        if start.elapsed() > Duration::from_secs(30) {
            panic!("sem segmento: {:?}", ipc.send_command(Cmd::GetStatus));
        }
        if let Some(row) = db
            .query_timeline_page(0, i64::MAX, None, 1)
            .unwrap()
            .items
            .pop()
        {
            break row.segment;
        }
        thread::sleep(Duration::from_millis(30));
    };
    let root = ManagedBufferRoot::open_existing(
        &config
            .buffer_root
            .join("IzanagiBuffer")
            .join(fs::read_to_string(f.home.join("buffer-id")).unwrap()),
    )
    .unwrap();
    let bytes = fs::read(root.resolve_safe_rel_path(&seg.rel_path).unwrap()).unwrap();
    let verified = parse_and_verify_fragment_m4s(&bytes).unwrap();
    assert_eq!(verified.tracks.len(), 5);
    assert!(verified
        .tracks
        .iter()
        .all(|t| t.sample_count > 0 && t.total_payload_bytes > 0));
    assert!(verified.tracks[0].first_sample_is_sync);
    let thumbs = db
        .list_thumbnails_in_range(seg.session_id, 0, seg.end_ms, None, 128)
        .unwrap()
        .0;
    assert!(!thumbs.is_empty());
    for t in thumbs {
        let jpg = fs::read(root.resolve_safe_rel_path(&t.rel_path).unwrap()).unwrap();
        let img = image::load_from_memory_with_format(&jpg, image::ImageFormat::Jpeg).unwrap();
        assert_eq!((img.width(), img.height()), (160, 90));
    }
    ipc.send_command(Cmd::ToggleRecording).unwrap();
    drop(window);
    check_exports(&mut ipc, &db, &config, &seg);
    ipc.send_command(Cmd::ShutdownDaemon { allow_exit: true })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while daemon.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50));
    }
    assert!(daemon.0.wait().unwrap().success());
}

fn check_exports(
    ipc: &mut NamedPipeClient,
    db: &StoreIndex,
    config: &AppConfig,
    seg: &izanagi::store::SegmentRecord,
) {
    for (mode, n) in [(ExportMode::Mixed, 2), (ExportMode::Editing, 4)] {
        let path = config.export_root.join(format!("{mode:?}.mp4"));
        let response = ipc
            .send_command(Cmd::PlanExport {
                session_id: seg.session_id,
                game_name: "B10".into(),
                in_ms: seg.start_ms,
                out_ms: seg.end_ms,
                mode,
                local_path: path.to_string_lossy().into_owned(),
                strategy: MultiRunStrategy::SplitByRunNo,
                request_key: None,
                ttl_ms: None,
            })
            .unwrap();
        let Reply::ExportPlanned {
            export_id,
            plan_id,
            request_key,
            ..
        } = response.payload
        else {
            panic!("{response:?}")
        };
        let reply = ipc
            .send_command(Cmd::ConfirmExportPlan {
                plan_id,
                request_key,
                upload: false,
            })
            .unwrap();
        assert!(
            matches!(reply.payload, Reply::ExportPlanConfirmed { .. }),
            "{reply:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let job = db.get_export_outcome(export_id).unwrap().unwrap();
            if job.export.state.is_terminal() {
                assert_eq!(job.export.state, ExportDbState::LocalReady, "{job:?}");
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(100));
        }
        let info = inspect_exported_mp4(&path).unwrap();
        assert_eq!(info.top_level_boxes, [*b"ftyp", *b"moov", *b"mdat"]);
        assert!(info.moov_before_mdat && !info.has_uuid_box && info.movie_duration > 0);
        assert_eq!(info.tracks.len(), n);
        assert!(info.tracks.iter().all(|t| t.sample_count > 0
            && t.uses_co64
            && t.co64_entry_count > 0
            && t.sample_payload_sha256s.len() == t.sample_count as usize));
        assert!(db
            .get_export_pinned_segment_ids(export_id)
            .unwrap()
            .is_empty());
    }
}
