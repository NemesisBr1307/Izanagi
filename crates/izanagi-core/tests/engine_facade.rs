use izanagi_core::encode::{EncodedAacPacket, AUDIO_TRACK_IDS};
use izanagi_core::engine::actor::{BreakReason, PauseReason};
use izanagi_core::engine::clock::{Clock, FakeClock};
use izanagi_core::engine::config::{AppConfig, AudioMixConfig, ConfigPatch};
use izanagi_core::engine::export_ops::{OptionalService, SuggestedGameAction};
use izanagi_core::engine::facade::{
    Command, CommandReply, CoreError, CoreEvent, EngineOptions, EventSink, IzanagiEngine,
    NoopEventSink, PublishResult, COMMAND_QUEUE_CAPACITY,
};
use izanagi_core::media::{
    default_synthetic_aac_asc, default_synthetic_h264_sps_pps, inspect_exported_mp4,
    pts_90k_to_48k, MultiRunStrategy, SOURCE_MASK_MAX, TRACK_ID_DISCORD_AUDIO,
    TRACK_ID_GAME_AUDIO, TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use izanagi_core::platform::shortcuts::{ShortcutAction, ShortcutBinding, ShortcutModifiers};
use izanagi_core::sources::{AudioFeedEvent, AudioFeedSource, VideoFrameSource, VideoSourceEvent};
use izanagi_core::store::{
    recover_store, ExportMode, FakeVolumeSpaceProvider, ManagedBufferRoot, RecoveryOptions,
    StoreIndex, ThumbnailPayload,
};
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_test_dir(tag: &str) -> PathBuf {
    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "izanagi-lote1-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("criar diretório temporário");
    dir
}

fn make_annex_b_idr(sps: &[u8], pps: &[u8], tag: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(sps);
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(pps);
    out.extend_from_slice(&[0, 0, 0, 1, 0x65]);
    out.extend_from_slice(&tag.to_be_bytes());
    out.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
    out
}

fn make_annex_b_p(tag: u32) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1, 0x41];
    out.extend_from_slice(&tag.to_be_bytes());
    out.extend_from_slice(&[0x11, 0x22, 0x33]);
    out
}

fn make_aac_batch_for_window(
    run_no: u32,
    start_ms: u64,
    duration_ms: u64,
    seed: u32,
) -> [Vec<EncodedAacPacket>; 4] {
    let start_48k = pts_90k_to_48k(start_ms * 90);
    let total_samples_48k = (duration_ms * 48).max(1024);
    let frame_count = (total_samples_48k / 1024).max(1);
    std::array::from_fn(|idx| {
        let track_id = AUDIO_TRACK_IDS[idx];
        (0..frame_count)
            .map(|i| {
                let mut raw_aac = vec![0xDE, track_id as u8];
                raw_aac.extend_from_slice(&(seed.wrapping_add(i as u32)).to_be_bytes());
                raw_aac.extend_from_slice(&[0x55, 0x66, 0x77, 0x88]);
                EncodedAacPacket {
                    track_id,
                    run_no,
                    pts_48k: start_48k + i * 1024,
                    duration_48k: 1024,
                    priming_trim_samples: 0,
                    trailing_trim_samples: 0,
                    raw_aac,
                }
            })
            .collect()
    })
}

struct ScriptedVideoSource {
    events: VecDeque<VideoSourceEvent>,
    stopped: bool,
}

impl ScriptedVideoSource {
    fn from_events(events: Vec<VideoSourceEvent>) -> Self {
        Self {
            events: events.into(),
            stopped: false,
        }
    }
}

impl VideoFrameSource for ScriptedVideoSource {
    fn dimensions(&self) -> (u32, u32) {
        (1280, 720)
    }

    fn poll_events(&mut self) -> Vec<VideoSourceEvent> {
        self.events.drain(..).collect()
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}

struct ScriptedAudioSource {
    events: VecDeque<AudioFeedEvent>,
    asc: Vec<u8>,
    source_mask: u8,
}

impl ScriptedAudioSource {
    fn from_events(events: Vec<AudioFeedEvent>) -> Self {
        Self {
            events: events.into(),
            asc: default_synthetic_aac_asc(),
            source_mask: SOURCE_MASK_MAX,
        }
    }
}

impl AudioFeedSource for ScriptedAudioSource {
    fn poll_events(&mut self) -> Vec<AudioFeedEvent> {
        self.events.drain(..).collect()
    }

    fn audio_specific_config(&self) -> Vec<u8> {
        self.asc.clone()
    }

    fn source_mask(&self) -> u8 {
        self.source_mask
    }

    fn stop(&mut self) {}
}

struct RecordingEventSink {
    events: Mutex<Vec<CoreEvent>>,
}

impl RecordingEventSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
        })
    }

    fn snapshot(&self) -> Vec<CoreEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl EventSink for RecordingEventSink {
    fn try_publish(&self, event: CoreEvent) -> PublishResult {
        if let Ok(mut g) = self.events.lock() {
            g.push(event);
            PublishResult::Published
        } else {
            PublishResult::Closed
        }
    }
}

struct SlowEventSink {
    delay: Duration,
    received: AtomicUsize,
}

impl SlowEventSink {
    fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            delay,
            received: AtomicUsize::new(0),
        })
    }
}

impl EventSink for SlowEventSink {
    fn try_publish(&self, _event: CoreEvent) -> PublishResult {
        std::thread::sleep(self.delay);
        self.received.fetch_add(1, Ordering::Relaxed);
        PublishResult::Published
    }
}

fn build_synthetic_run_sources(
    base_utc_ms: i64,
    run_no: u32,
    start_ms: u64,
    duration_ms: u64,
    seed: u32,
) -> (Box<dyn VideoFrameSource>, Box<dyn AudioFeedSource>) {
    let (sps, pps) = default_synthetic_h264_sps_pps();
    let mut video_events = Vec::new();
    // 30 fps (3000 ticks de 90 kHz por frame), IDR a cada 1 s (30 frames)
    let frame_count = (duration_ms * 30 / 1_000).max(2);
    for i in 0..frame_count {
        let rel_ms = start_ms + (i * 1_000) / 30;
        let pts_90k = rel_ms * 90;
        let utc_ms = base_utc_ms + rel_ms as i64;
        let is_idr = i % 30 == 0;
        let annex_b = if is_idr {
            make_annex_b_idr(&sps, &pps, seed.wrapping_add(i as u32))
        } else {
            make_annex_b_p(seed.wrapping_add(i as u32))
        };
        video_events.push(VideoSourceEvent::EncodedPacket {
            pts_90k,
            utc_ms,
            is_idr,
            annex_b,
        });
    }
    video_events.push(VideoSourceEvent::ThumbnailReady(ThumbnailPayload {
        timestamp_ms: start_ms + 500,
        width: 160,
        height: 90,
        jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xE0, (seed & 0xFF) as u8, 0xFF, 0xD9],
    }));

    let audio_events = vec![AudioFeedEvent::EncodedBatch {
        tracks: make_aac_batch_for_window(run_no, start_ms, duration_ms + 500, seed),
        source_mask: SOURCE_MASK_MAX,
    }];

    (
        Box::new(ScriptedVideoSource::from_events(video_events)),
        Box::new(ScriptedAudioSource::from_events(audio_events)),
    )
}

#[test]
fn queue_saturation_returns_queue_full_and_out_of_band_shutdown_never_deadlocks() {
    let dir = unique_test_dir("queue-sat");
    let pause_gate = Arc::new((Mutex::new(true), Condvar::new()));
    let mut cfg = AppConfig::default();
    cfg.buffer_root = dir.join("buf");
    cfg.export_root = dir.join("exp");

    let engine = IzanagiEngine::start(
        EngineOptions {
            config_path: Some(dir.join("config.json")),
            home_dir: Some(dir.clone()),
            initial_config: Some(cfg),
            test_pause_gate: Some(Arc::clone(&pause_gate)),
            ..Default::default()
        },
        Arc::new(NoopEventSink),
    )
    .expect("iniciar motor");
    let handle = engine.handle();

    // Preenche todas as 64 vagas da fila sincronizada sem consumir do worker pausado.
    let mut receivers = Vec::with_capacity(COMMAND_QUEUE_CAPACITY);
    for _ in 0..COMMAND_QUEUE_CAPACITY {
        let rx = handle
            .submit(Command::GetSnapshot)
            .expect("enfileirar até a capacidade 64");
        receivers.push(rx);
    }

    // 65º comando deve retornar QueueFull imediatamente, sem bloquear.
    let overflow = handle.submit(Command::GetSnapshot);
    assert!(matches!(
        overflow,
        Err(CoreError::QueueFull {
            capacity: COMMAND_QUEUE_CAPACITY
        })
    ));

    // Shutdown fora de banda com a fila 100% saturada e worker pausado no gate não pode travar.
    let started = Instant::now();
    let report = engine
        .shutdown()
        .expect("shutdown fora de banda sob fila cheia");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "shutdown demorou demais: {:?}",
        started.elapsed()
    );
    assert_eq!(report.drained_commands, COMMAND_QUEUE_CAPACITY);

    // Todos os receptores drenados recebem ShutdownInProgress.
    for rx in receivers {
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(1)),
            Err(CoreError::ShutdownInProgress)
        ));
    }

    // Após shutdown, novos comandos também falham imediatamente.
    assert!(matches!(
        handle.submit(Command::GetSnapshot),
        Err(CoreError::ShutdownInProgress)
    ));
}

#[test]
fn hot_buffer_root_swap_rejects_active_plans_and_jobs_and_succeeds_when_idle() {
    let dir = unique_test_dir("hot-swap");
    let buf_a = dir.join("buf_a");
    let buf_b = dir.join("buf_b");
    let exp_dir = dir.join("exports");
    let cfg_path = dir.join("config.json");

    let base_utc = 1_740_000_000_000i64;
    let clock = Arc::new(FakeClock::new_10mhz(base_utc));
    let mut cfg = AppConfig::default();
    cfg.buffer_root = buf_a.clone();
    cfg.export_root = exp_dir.clone();
    cfg.save_atomic(&cfg_path).expect("salvar config inicial");

    let sink = RecordingEventSink::new();
    let engine = IzanagiEngine::start(
        EngineOptions {
            config_path: Some(cfg_path.clone()),
            home_dir: Some(dir.clone()),
            initial_config: Some(cfg),
            clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
            volume_provider: Some(Arc::new(FakeVolumeSpaceProvider::new(
                80_000_000_000,
            ))),
            ..Default::default()
        },
        sink.clone(),
    )
    .expect("iniciar motor");
    let handle = engine.handle();

    // Publica 2 segmentos (10 s) no buffer A.
    let (vsrc, asrc) = build_synthetic_run_sources(base_utc, 1, 0, 10_500, 100);
    let session_id = match handle
        .call(
            Command::StartSimulatedSession {
                exe_key: "valorant.exe".to_string(),
                display_name: "VALORANT".to_string(),
                width: 1280,
                height: 720,
                fps: 30,
                video: vsrc,
                audio: asrc,
            },
            Duration::from_secs(5),
        )
        .expect("iniciar sessão simulada")
    {
        CommandReply::SimulatedSessionStarted { session_id, .. } => session_id,
        other => panic!("inesperado: {other:?}"),
    };
    let _ = handle
        .call(Command::StopSimulatedSession, Duration::from_secs(5))
        .expect("parar sessão simulada");

    let layout_a = handle
        .media_reader()
        .get_session_media_layout(session_id)
        .expect("ler layout no buffer A");
    assert!(!layout_a.segments.is_empty());
    let seg_id = layout_a.segments[0].segment_id;

    // 1) Bloqueio por plano `planning`.
    let plan_id_row = match handle
        .call(
            Command::CreateExportPlan {
                session_id,
                game_name: "VALORANT".to_string(),
                in_ms: 0,
                out_ms: 5_000,
                mode: ExportMode::Mixed,
                local_path: exp_dir.join("p1.mp4").to_string_lossy().to_string(),
                segment_ids: vec![seg_id],
                ttl_ms: Some(60_000),
            },
            Duration::from_secs(5),
        )
        .expect("criar plano")
    {
        CommandReply::ExportPlanCreated { export_id, .. } => export_id,
        other => panic!("inesperado: {other:?}"),
    };

    let swap_err = handle.call(
        Command::SetConfig {
            expected_revision: 1,
            patch: ConfigPatch {
                buffer_root: Some(buf_b.clone()),
                ..Default::default()
            },
        },
        Duration::from_secs(5),
    );
    match swap_err {
        Err(CoreError::BufferSwapConflict {
            active_export_ids, ..
        }) => {
            assert!(active_export_ids.contains(&plan_id_row));
        }
        other => panic!("esperava BufferSwapConflict por planning, recebeu {other:?}"),
    }
    handle
        .call(
            Command::ReleasePlan {
                export_id: plan_id_row,
            },
            Duration::from_secs(5),
        )
        .expect("liberar plano");

    // 2) Bloqueio por job `awaiting_tail` (SaveLast).
    let sl_id = match handle
        .call(
            Command::StartSaveLast {
                session_id,
                game_name: "VALORANT".to_string(),
                in_ms: 0,
                out_ms: 5_000,
                mode: ExportMode::Mixed,
                local_path: exp_dir.join("sl1.mp4").to_string_lossy().to_string(),
                request_key: None,
                upload: false,
            },
            Duration::from_secs(5),
        )
        .expect("iniciar SaveLast")
    {
        CommandReply::SaveLastJobCreated { export_id, .. } => export_id,
        other => panic!("inesperado: {other:?}"),
    };
    let swap_err2 = handle.call(
        Command::SetConfig {
            expected_revision: 1,
            patch: ConfigPatch {
                buffer_root: Some(buf_b.clone()),
                ..Default::default()
            },
        },
        Duration::from_secs(5),
    );
    match swap_err2 {
        Err(CoreError::BufferSwapConflict {
            active_export_ids, ..
        }) => {
            assert!(active_export_ids.contains(&sl_id));
        }
        other => panic!("esperava BufferSwapConflict por awaiting_tail, recebeu {other:?}"),
    }
    handle
        .call(Command::CancelExport { export_id: sl_id }, Duration::from_secs(5))
        .expect("cancelar SaveLast");

    // 3) Bloqueio por job `queued`.
    let (queued_id, queued_plan, queued_key) = match handle
        .call(
            Command::CreateExportPlan {
                session_id,
                game_name: "VALORANT".to_string(),
                in_ms: 0,
                out_ms: 5_000,
                mode: ExportMode::Mixed,
                local_path: exp_dir.join("q1.mp4").to_string_lossy().to_string(),
                segment_ids: vec![seg_id],
                ttl_ms: Some(60_000),
            },
            Duration::from_secs(5),
        )
        .expect("criar plano 2")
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
                plan_id: queued_plan,
                request_key: queued_key,
                upload: false,
            },
            Duration::from_secs(5),
        )
        .expect("confirmar para queued");

    let swap_err3 = handle.call(
        Command::SetConfig {
            expected_revision: 1,
            patch: ConfigPatch {
                buffer_root: Some(buf_b.clone()),
                ..Default::default()
            },
        },
        Duration::from_secs(5),
    );
    match swap_err3 {
        Err(CoreError::BufferSwapConflict {
            active_export_ids, ..
        }) => {
            assert!(active_export_ids.contains(&queued_id));
        }
        other => panic!("esperava BufferSwapConflict por queued, recebeu {other:?}"),
    }
    handle
        .call(
            Command::CancelExport {
                export_id: queued_id,
            },
            Duration::from_secs(5),
        )
        .expect("cancelar queued");

    // 4) Agora sem planos/jobs ativos, a troca a quente deve suceder!
    assert_eq!(handle.media_reader().storage_generation(), 0);
    let updated = handle
        .call(
            Command::SetConfig {
                expected_revision: 1,
                patch: ConfigPatch {
                    buffer_root: Some(buf_b.clone()),
                    ..Default::default()
                },
            },
            Duration::from_secs(5),
        )
        .expect("troca a quente de buffer_root deve suceder sem jobs ativos");
    match updated {
        CommandReply::ConfigUpdated {
            config,
            storage_generation,
        } => {
            assert_eq!(config.buffer_root, buf_b);
            assert_eq!(config.revision, 2);
            assert_eq!(storage_generation, 1);
        }
        other => panic!("inesperado: {other:?}"),
    }

    assert_eq!(handle.media_reader().storage_generation(), 1);
    let new_page = handle
        .media_reader()
        .query_timeline(base_utc - 10_000, base_utc + 60_000, None, 50)
        .expect("ler timeline do novo buffer");
    assert!(new_page.items.is_empty());

    let report = engine.shutdown().expect("shutdown limpo");
    assert_eq!(report.storage_generation, 1);

    let events = sink.snapshot();
    assert!(events.iter().any(|e| matches!(
        e,
        CoreEvent::StorageChanged {
            storage_generation: 1,
            buffer_root,
            ..
        } if buffer_root == &buf_b
    )));
}

#[test]
fn simulated_lifecycle_media_reader_and_mixed_and_editing_remux_end_to_end() {
    let dir = unique_test_dir("sim-lifecycle");
    let base_utc = 1_741_000_000_000i64;
    let clock = Arc::new(FakeClock::new_10mhz(base_utc));
    let mut cfg = AppConfig::default();
    cfg.buffer_root = dir.join("buf");
    cfg.export_root = dir.join("exp");
    fs::create_dir_all(&cfg.export_root).expect("export dir");

    let sink = RecordingEventSink::new();
    let engine = IzanagiEngine::start(
        EngineOptions {
            config_path: Some(dir.join("config.json")),
            home_dir: Some(dir.clone()),
            initial_config: Some(cfg.clone()),
            clock: Some(Arc::clone(&clock) as Arc<dyn Clock>),
            volume_provider: Some(Arc::new(FakeVolumeSpaceProvider::new(
                80_000_000_000,
            ))),
            ..Default::default()
        },
        sink.clone(),
    )
    .expect("iniciar motor");
    let handle = engine.handle();

    // Run 1: 0..10.5 s
    let (v1, a1) = build_synthetic_run_sources(base_utc, 1, 0, 10_500, 1_000);
    let session_id = match handle
        .call(
            Command::StartSimulatedSession {
                exe_key: "cs2.exe".to_string(),
                display_name: "Counter-Strike 2".to_string(),
                width: 1280,
                height: 720,
                fps: 30,
                video: v1,
                audio: a1,
            },
            Duration::from_secs(5),
        )
        .expect("iniciar run 1")
    {
        CommandReply::SimulatedSessionStarted { session_id, run_no } => {
            assert_eq!(run_no, 1);
            session_id
        }
        other => panic!("inesperado: {other:?}"),
    };

    // Pausa (sela segmento restante do run 1)
    let paused = handle
        .call(
            Command::PauseSimulatedSession {
                reason: PauseReason::FocusLost,
            },
            Duration::from_secs(5),
        )
        .expect("pausar sessão");
    assert!(matches!(
        paused,
        CommandReply::SimulatedSessionPaused {
            session_id: sid,
            ..
        } if sid == session_id
    ));

    // Retoma run 2 após lacuna de pausa (15..21 s)
    let (v2, a2) = build_synthetic_run_sources(base_utc, 2, 15_000, 6_000, 2_000);
    let resumed = handle
        .call(
            Command::ResumeSimulatedSession {
                break_reason: BreakReason::Focus,
                video: v2,
                audio: a2,
            },
            Duration::from_secs(5),
        )
        .expect("retomar run 2");
    assert!(matches!(
        resumed,
        CommandReply::SimulatedSessionResumed {
            session_id: sid,
            run_no: 2,
        } if sid == session_id
    ));

    // Encerra sessão (sela segmento do run 2)
    handle
        .call(Command::StopSimulatedSession, Duration::from_secs(5))
        .expect("encerrar sessão");

    // MediaReader independente (SQLite read-only) lê timeline, miniaturas cruas e bytes por range!
    let reader = handle.media_reader();
    let page = reader
        .query_timeline(base_utc - 5_000, base_utc + 60_000, None, 100)
        .expect("ler timeline pelo MediaReader");
    assert!(page.items.len() >= 2);
    assert!(page.items.iter().any(|s| s.segment.run_no == 1));
    assert!(page.items.iter().any(|s| s.segment.run_no == 2));

    let layout = reader
        .get_session_media_layout(session_id)
        .expect("layout pelo MediaReader");
    assert!(PathBuf::from(&layout.init_abs_path).exists());
    let first_seg = &layout.segments[0];
    let full = reader
        .read_segment_bytes(first_seg.segment_id)
        .expect("ler segmento inteiro");
    assert!(full.len() >= 16);
    let head = reader
        .read_segment_range(first_seg.segment_id, 0, 16)
        .expect("ler range 0..16 do segmento");
    assert_eq!(head.as_slice(), &full[..16]);
    let past_eof = reader
        .read_segment_range(first_seg.segment_id, full.len() as u64 + 1, 16)
        .expect("range além do fim retorna vazio");
    assert!(past_eof.is_empty());

    let (thumbs, _, _) = reader
        .list_thumbnails(session_id, 0, 30_000, None, 64)
        .expect("listar miniaturas pelo MediaReader");
    assert!(!thumbs.is_empty());
    let (_thumb_desc, raw_jpeg) = reader
        .read_thumbnail_bytes(thumbs[0].thumbnail_id)
        .expect("ler JPEG cru (sem Base64)")
        .expect("miniatura presente");
    assert!(raw_jpeg.starts_with(&[0xFF, 0xD8]));

    // Exportação em modo Mixed (2 trilhas: vídeo + mix) e modo Editing (5 trilhas).
    for (mode, filename, expected_tracks) in [
        (
            ExportMode::Mixed,
            "clip_mixed.mp4",
            vec![TRACK_ID_VIDEO, TRACK_ID_MIX_AUDIO],
        ),
        (
            ExportMode::Editing,
            "clip_editing.mp4",
            vec![
                TRACK_ID_VIDEO,
                TRACK_ID_GAME_AUDIO,
                TRACK_ID_DISCORD_AUDIO,
                TRACK_ID_MIC_AUDIO,
                TRACK_ID_MIX_AUDIO,
            ],
        ),
    ] {
        let out_path = cfg.export_root.join(filename);
        let planned = match handle
            .call(
                Command::PlanExport {
                    session_id,
                    game_name: "Counter-Strike 2".to_string(),
                    in_ms: 1_500,
                    out_ms: 8_000,
                    mode,
                    local_path: out_path.to_string_lossy().to_string(),
                    strategy: MultiRunStrategy::CompactWithElst,
                    request_key: None,
                    ttl_ms: Some(60_000),
                },
                Duration::from_secs(5),
            )
            .expect("planejar export")
        {
            CommandReply::ExportPlanned(summary) => summary,
            other => panic!("inesperado: {other:?}"),
        };
        assert_eq!(planned.actual_in_ms, 1_000);

        handle
            .call(
                Command::ConfirmExportPlan {
                    plan_id: planned.plan_id,
                    request_key: planned.request_key,
                    upload: false,
                },
                Duration::from_secs(5),
            )
            .expect("confirmar export");

        let done = handle
            .call(
                Command::ExecuteExport {
                    export_id: planned.export_id,
                    strategy: MultiRunStrategy::CompactWithElst,
                },
                Duration::from_secs(10),
            )
            .expect("executar remux");
        match done {
            CommandReply::ExportCompleted {
                encoder_calls,
                output_paths,
                ..
            } => {
                assert_eq!(encoder_calls, 0);
                assert_eq!(output_paths.len(), 1);
            }
            other => panic!("inesperado: {other:?}"),
        }

        let inspected = inspect_exported_mp4(&out_path).expect("inspecionar MP4 exportado");
        let track_ids: Vec<u32> = inspected.tracks.iter().map(|t| t.track_id).collect();
        assert_eq!(track_ids, expected_tracks);
        assert!(!inspected.has_uuid_box);
        assert!(inspected.tracks.iter().all(|t| t.sample_count > 0));
    }

    let _ = engine.shutdown().expect("shutdown limpo");
}

#[test]
fn slow_event_sink_never_delays_segment_publication() {
    let dir = unique_test_dir("slow-sink");
    let base_utc = 1_742_000_000_000i64;
    let mut cfg = AppConfig::default();
    cfg.buffer_root = dir.join("buf");
    cfg.export_root = dir.join("exp");

    // Cada evento leva 120 ms no sink lento — se o núcleo bloqueasse, 6+ eventos levariam >= 720 ms.
    let slow_sink = SlowEventSink::new(Duration::from_millis(120));
    let engine = IzanagiEngine::start(
        EngineOptions {
            config_path: Some(dir.join("config.json")),
            home_dir: Some(dir.clone()),
            initial_config: Some(cfg),
            clock: Some(Arc::new(FakeClock::new_10mhz(base_utc))),
            volume_provider: Some(Arc::new(FakeVolumeSpaceProvider::new(
                80_000_000_000,
            ))),
            ..Default::default()
        },
        slow_sink,
    )
    .expect("iniciar motor");
    let handle = engine.handle();

    let (vsrc, asrc) = build_synthetic_run_sources(base_utc, 1, 0, 16_000, 3_000);
    let started = Instant::now();
    let _ = handle
        .call(
            Command::StartSimulatedSession {
                exe_key: "hades.exe".to_string(),
                display_name: "Hades".to_string(),
                width: 1280,
                height: 720,
                fps: 30,
                video: vsrc,
                audio: asrc,
            },
            Duration::from_secs(5),
        )
        .expect("publicar segmentos com sink lento");
    let _ = handle
        .call(Command::StopSimulatedSession, Duration::from_secs(5))
        .expect("encerrar sessão");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_millis(450),
        "EventSink lento não pode bloquear publicação de segmentos (levou {:?})",
        elapsed
    );

    let _ = engine.shutdown().expect("shutdown limpo");
}

#[test]
fn config_preserves_unknown_nested_fields_legacy_pause_defaults_and_revision_conflict() {
    let dir = unique_test_dir("cfg-compat");
    let cfg_path = dir.join("config.json");
    let buf_dir = dir.join("buf");
    let exp_dir = dir.join("exp");
    fs::create_dir_all(&buf_dir).unwrap();
    fs::create_dir_all(&exp_dir).unwrap();

    // JSON legado sem `pause_when_minimized`/`pause_on_focus_loss`, mas com campos extras futuros.
    let mut base_cfg = AppConfig::default();
    base_cfg.revision = 4;
    base_cfg.buffer_root = buf_dir;
    base_cfg.export_root = exp_dir;
    base_cfg.fps = 60;
    let mut raw_json = serde_json::to_value(&base_cfg).unwrap();
    let root_obj = raw_json.as_object_mut().unwrap();
    root_obj.remove("pause_when_minimized");
    root_obj.remove("pause_on_focus_loss");
    root_obj.insert(
        "future_tauri_shell".to_string(),
        serde_json::json!({
            "theme": "obsidian",
            "sidebar_collapsed": true
        }),
    );
    root_obj
        .get_mut("audio")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .insert(
            "future_noise_gate_db".to_string(),
            serde_json::json!(-42.5),
        );
    fs::write(&cfg_path, serde_json::to_vec_pretty(&raw_json).unwrap()).unwrap();

    let engine = IzanagiEngine::start(
        EngineOptions {
            config_path: Some(cfg_path.clone()),
            home_dir: Some(dir.clone()),
            ..Default::default()
        },
        Arc::new(NoopEventSink),
    )
    .expect("iniciar motor a partir de config.json legado");
    let handle = engine.handle();

    let loaded = match handle
        .call(Command::GetConfig, Duration::from_secs(5))
        .expect("ler config")
    {
        CommandReply::Config { config, .. } => config,
        other => panic!("inesperado: {other:?}"),
    };
    assert_eq!(loaded.revision, 4);
    assert!(loaded.pause_when_minimized);
    assert!(!loaded.pause_on_focus_loss);

    // Conflito otimista de revisão.
    let conflict = handle.call(
        Command::SetConfig {
            expected_revision: 3,
            patch: ConfigPatch {
                fps: Some(30),
                ..Default::default()
            },
        },
        Duration::from_secs(5),
    );
    assert!(matches!(
        conflict,
        Err(CoreError::ConfigRevisionConflict {
            expected: 3,
            actual: 4
        })
    ));

    // Patch válido preservando campos desconhecidos raiz e aninhados.
    let mut mix = AudioMixConfig::default();
    mix.mic_gain = 1.5;
    handle
        .call(
            Command::SetConfig {
                expected_revision: 4,
                patch: ConfigPatch {
                    fps: Some(30),
                    audio: Some(mix),
                    ..Default::default()
                },
            },
            Duration::from_secs(5),
        )
        .expect("aplicar patch");

    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(saved["revision"], 5);
    assert_eq!(saved["fps"], 30);
    assert_eq!(saved["future_tauri_shell"]["theme"], "obsidian");
    assert_eq!(saved["future_tauri_shell"]["sidebar_collapsed"], true);
    assert_eq!(saved["audio"]["future_noise_gate_db"], -42.5);
    assert_eq!(saved["audio"]["mic_gain"], 1.5);

    // ResolveSuggestedGame atualiza allowlist e persiste.
    let resolved = handle
        .call(
            Command::ResolveSuggestedGame {
                exe_key: "eldenring.exe".to_string(),
                display_name: "Elden Ring".to_string(),
                action: SuggestedGameAction::AllowAndRecord,
            },
            Duration::from_secs(5),
        )
        .expect("autorizar jogo sugerido");
    match resolved {
        CommandReply::ConfigUpdated { config, .. } => {
            assert!(config.allowlist.contains(&"eldenring.exe".to_string()));
        }
        other => panic!("inesperado: {other:?}"),
    }

    let _ = engine.shutdown().expect("shutdown limpo");
}

#[test]
fn shortcuts_conflicts_optional_feature_boundaries_save_last_cancel_and_double_recovery() {
    let dir = unique_test_dir("boundaries-recovery");
    let base_utc = 1_743_000_000_000i64;
    let mut cfg = AppConfig::default();
    cfg.buffer_root = dir.join("buf");
    cfg.export_root = dir.join("exp");
    fs::create_dir_all(&cfg.export_root).unwrap();

    let managed = ManagedBufferRoot::initialize(&cfg.buffer_root, None).unwrap();
    let db_path = managed.dir().join("index.sqlite");

    let engine = IzanagiEngine::start(
        EngineOptions {
            config_path: Some(dir.join("config.json")),
            home_dir: Some(dir.clone()),
            db_path: Some(db_path.clone()),
            managed_root: Some(managed.clone()),
            initial_config: Some(cfg.clone()),
            clock: Some(Arc::new(FakeClock::new_10mhz(base_utc))),
            volume_provider: Some(Arc::new(FakeVolumeSpaceProvider::new(
                80_000_000_000,
            ))),
            ..Default::default()
        },
        Arc::new(NoopEventSink),
    )
    .expect("iniciar motor");
    let handle = engine.handle();

    // Conflito explícito de atalhos duplicados.
    let dup = ShortcutBinding {
        id: 1,
        action: ShortcutAction::OpenUi,
        modifiers: ShortcutModifiers::ctrl_alt(),
        vk: 0x78,
        label: "Ctrl+Alt+F9".to_string(),
    };
    let dup2 = ShortcutBinding {
        id: 2,
        action: ShortcutAction::SaveLast,
        modifiers: ShortcutModifiers::ctrl_alt(),
        vk: 0x78,
        label: "Ctrl+Alt+F9".to_string(),
    };
    assert!(matches!(
        handle.call(
            Command::UpdateShortcuts {
                bindings: vec![dup, dup2],
            },
            Duration::from_secs(5),
        ),
        Err(CoreError::ShortcutConflict { .. })
    ));

    // Fronteiras de features opcionais (`discord-rpc` / `drive`).
    assert!(matches!(
        handle.call(
            Command::Voice {
                action: "join".to_string(),
            },
            Duration::from_secs(5),
        ),
        Err(CoreError::UnsupportedFeature { ref feature, .. }) if feature == "discord-rpc"
    ));
    assert!(matches!(
        handle.call(
            Command::ConnectService {
                service: OptionalService::Discord,
            },
            Duration::from_secs(5),
        ),
        Err(CoreError::UnsupportedFeature { ref feature, .. }) if feature == "discord-rpc"
    ));
    assert!(matches!(
        handle.call(
            Command::ConnectService {
                service: OptionalService::GoogleDrive,
            },
            Duration::from_secs(5),
        ),
        Err(CoreError::UnsupportedFeature { ref feature, .. }) if feature == "drive"
    ));
    assert!(matches!(
        handle.call(
            Command::RetryUpload { export_id: 1 },
            Duration::from_secs(5),
        ),
        Err(CoreError::UnsupportedFeature { ref feature, .. }) if feature == "drive"
    ));
    assert!(matches!(
        handle.call(
            Command::SaveLast {
                seconds: 30,
                upload: true,
            },
            Duration::from_secs(5),
        ),
        Err(CoreError::UnsupportedFeature { ref feature, .. }) if feature == "drive"
    ));

    // SaveLast com cauda aberta + cancelamento liberando pins e removendo snapshot de cauda.
    let (vsrc, asrc) = build_synthetic_run_sources(base_utc, 1, 0, 7_500, 5_000);
    let _ = handle
        .call(
            Command::StartSimulatedSession {
                exe_key: "rocketleague.exe".to_string(),
                display_name: "Rocket League".to_string(),
                width: 1280,
                height: 720,
                fps: 30,
                video: vsrc,
                audio: asrc,
            },
            Duration::from_secs(5),
        )
        .expect("iniciar sessão");

    let (sl_id, tail_rel) = match handle
        .call(
            Command::TriggerSimulatedSaveLast {
                duration_ms: 6_000,
                request_key: Some("req-sl-tail-cancel".to_string()),
                local_path: cfg
                    .export_root
                    .join("sl_cancel.mp4")
                    .to_string_lossy()
                    .to_string(),
                mode: ExportMode::Mixed,
                max_video_pts_90k: Some(7_000 * 90),
            },
            Duration::from_secs(5),
        )
        .expect("disparar SaveLast com cauda aberta")
    {
        CommandReply::SaveLastJobCreated {
            export_id,
            tail_snapshot_path,
            ..
        } => (export_id, tail_snapshot_path),
        other => panic!("inesperado: {other:?}"),
    };
    let tail_rel = tail_rel.expect("deve ter gravado snapshot de cauda aberta");
    let tail_abs = managed.resolve_safe_rel_path(&tail_rel).unwrap();
    assert!(tail_abs.exists());

    let cancelled = handle
        .call(
            Command::CancelExport { export_id: sl_id },
            Duration::from_secs(5),
        )
        .expect("cancelar SaveLast");
    assert!(matches!(
        cancelled,
        CommandReply::ExportCancelled {
            export_id,
            tail_snapshot_removed: true,
            ..
        } if export_id == sl_id
    ));
    assert!(!tail_abs.exists());

    let _ = engine.shutdown().expect("shutdown limpo");

    // Duas recuperações consecutivas sobre cópia do índice v1 são idempotentes.
    let opts = RecoveryOptions::new(base_utc + 30_000).with_export_root(cfg.export_root);
    let r1 = recover_store(&db_path, &managed, &opts).expect("recuperação 1");
    let r2 = recover_store(&db_path, &managed, &opts).expect("recuperação 2");
    assert!(r1.sqlite_quick_check_ok);
    assert!(r2.sqlite_quick_check_ok);
    assert_eq!(r2.orphan_files_removed, 0);
    assert_eq!(r2.expired_plans_deleted, 0);
    assert_eq!(r2.invalid_plans_deleted, 0);

    let idx = StoreIndex::open(&db_path).expect("reabrir índice após duas recuperações");
    assert!(idx.list_active_pins().unwrap().is_empty());
}
