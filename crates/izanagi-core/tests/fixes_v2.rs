use izanagi_core::audio::{
    apply_mic_gain_and_mute, classify_vu_band, dbfs_to_normalized, format_dbfs_readout,
    linear_to_dbfs, MicVuMeterState, VuBand, VU_CLIP_HOLD_MS, VU_PEAK_HOLD_MS,
};
use izanagi_core::engine::actor::{
    ActorEffect, BreakReason, CaptureReadiness, DaemonActor, DaemonEvent, DaemonState, PauseReason,
};
use izanagi_core::engine::clock::FakeClock;
use izanagi_core::engine::config::{AppConfig, ConfigPatch};
use izanagi_core::detect::{
    CatalogGameRule, ForegroundWindowSnapshot, GameIdentity, ModuleProbeStatus, MonitorGeometry,
    ProcessRuntimeIdentity, RectPx, WindowStyleFlags,
};
use izanagi_core::engine::export_ops::execute_queued_export_job;
use izanagi_core::media::{
    build_unique_export_path, default_synthetic_aac_asc, default_synthetic_h264_sps_pps,
    format_export_timestamp_parts, hex_to_32_bytes, pts_90k_to_48k, sanitize_export_game_name,
    AudioTrimMap, FragmentSample, InitSegmentConfig, MultiRunStrategy, TrackFragmentData,
    SAMPLE_FLAG_NON_SYNC, SAMPLE_FLAG_SYNC_IDR, SOURCE_MASK_MAX, TRACK_ID_DISCORD_AUDIO,
    TRACK_ID_GAME_AUDIO, TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use izanagi_core::store::{
    CreateSaveLastParams, ExportDbState, ExportMode, ManagedBufferRoot, NewSessionParams,
    PublishFragmentRequest, SegmentWriter, StoreIndex,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const BASE_UTC_MS: i64 = 1_760_000_000_000;
static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_test_dir(label: &str) -> PathBuf {
    let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "izanagi-fixes-v2-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("criar diretório temporário");
    dir
}

fn make_config() -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.buffer_root = PathBuf::from("C:\\IzanagiFixesV2\\Buffer");
    cfg.export_root = PathBuf::from("C:\\IzanagiFixesV2\\Clips");
    cfg.known_catalog = vec![CatalogGameRule::new(
        "C:\\Games\\FortuneMill\\fortunemill.exe",
        "Fortune Mill",
    )];
    cfg.normalize();
    cfg
}

fn game_snapshot(hwnd: u64, pid: u32, creation_time: u64) -> ForegroundWindowSnapshot {
    ForegroundWindowSnapshot {
        runtime: ProcessRuntimeIdentity {
            hwnd,
            pid,
            process_creation_time_100ns: creation_time,
        },
        persistent_identity: Some(GameIdentity::from_exe_path(
            "C:\\Games\\FortuneMill\\fortunemill.exe",
            "Fortune Mill",
        )),
        window_rect: RectPx::from_size(1920, 1080),
        client_rect: RectPx::from_size(1920, 1080),
        monitor: MonitorGeometry::new(1920, 1080, 100),
        style: WindowStyleFlags::default(),
        wgc_available: true,
        has_audio_activity: true,
        module_probe: ModuleProbeStatus::Loaded(vec![
            "opengl32.dll".to_string(),
            "d3d11.dll".to_string(),
        ]),
        is_screen_locked: false,
        is_system_suspended: false,
    }
}

fn browser_snapshot() -> ForegroundWindowSnapshot {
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

fn start_recording(actor: &mut DaemonActor, clock: &FakeClock, snap: &ForegroundWindowSnapshot) {
    actor.handle(DaemonEvent::Arm);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    clock.advance_ms(800);
    actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap.clone()),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    let gen = actor
        .active_session()
        .expect("sessão ativa esperada")
        .generation;
    actor.handle(DaemonEvent::FirstIdrConfirmed { generation: gen });
}

fn build_synthetic_tracks(start_ms: u64, duration_ms: u64, seed: u32) -> Vec<TrackFragmentData> {
    let base_video_90k = start_ms * 90;
    let frame_dur_90k: u32 = 1500;
    let frame_count = ((duration_ms * 90) / u64::from(frame_dur_90k)) as usize;
    let mut video_samples = Vec::with_capacity(frame_count);
    for i in 0..frame_count {
        let is_idr = i % 60 == 0;
        let mut payload = Vec::with_capacity(20);
        payload.extend_from_slice(&16u32.to_be_bytes());
        payload.push(if is_idr { 0x65 } else { 0x41 });
        payload.extend_from_slice(&(seed * 1000 + i as u32).to_be_bytes());
        payload.extend_from_slice(&[0x55; 11]);
        video_samples.push(FragmentSample {
            duration: frame_dur_90k,
            flags: if is_idr {
                SAMPLE_FLAG_SYNC_IDR
            } else {
                SAMPLE_FLAG_NON_SYNC
            },
            data: payload,
        });
    }

    let base_audio_48k = pts_90k_to_48k(base_video_90k);
    let end_audio_48k =
        pts_90k_to_48k(base_video_90k + (frame_count as u64) * u64::from(frame_dur_90k));
    let aac_dur: u32 = 1024;
    let aac_count = ((end_audio_48k - base_audio_48k).div_ceil(u64::from(aac_dur))) as usize;

    let mut tracks = Vec::with_capacity(5);
    tracks.push(TrackFragmentData {
        track_id: TRACK_ID_VIDEO,
        base_media_decode_time: base_video_90k,
        samples: video_samples,
    });
    for &track_id in &[
        TRACK_ID_GAME_AUDIO,
        TRACK_ID_DISCORD_AUDIO,
        TRACK_ID_MIC_AUDIO,
        TRACK_ID_MIX_AUDIO,
    ] {
        let mut samples = Vec::with_capacity(aac_count);
        for i in 0..aac_count {
            let mut out = vec![0x21u8, track_id as u8];
            out.extend_from_slice(&(seed * 1000 + i as u32).to_be_bytes());
            out.extend_from_slice(&[0x33; 14]);
            samples.push(FragmentSample {
                duration: aac_dur,
                flags: SAMPLE_FLAG_SYNC_IDR,
                data: out,
            });
        }
        tracks.push(TrackFragmentData {
            track_id,
            base_media_decode_time: base_audio_48k,
            samples,
        });
    }
    tracks
}

/// Teste 1:
/// - `SetConfig` sem mudança de mídia preserva sessão e `run_no` ativos (sem resetar para `run=0`).
/// - Semente monotônica de `session_id` vinda do SQLite impede colisão/reset ao recriar `DaemonActor`.
/// - Por padrão (`pause_on_focus_loss = false`), dar Alt-Tab para o navegador NÃO pausa nem fragmenta;
///   minimizar a janela monitorada (`pause_when_minimized = true`) pausa em `PauseReason::Minimized`.
#[test]
fn non_media_config_reload_preserves_run_and_default_alt_tab_does_not_fragment() {
    let clock = FakeClock::new_10mhz(BASE_UTC_MS);
    let cfg = make_config();
    assert!(cfg.pause_when_minimized);
    assert!(!cfg.pause_on_focus_loss);

    let mut actor = DaemonActor::new(Arc::new(clock.clone()), cfg.clone()).unwrap();
    actor.seed_next_session_id(42);
    let snap = game_snapshot(0x1010, 4444, 999_000);

    start_recording(&mut actor, &clock, &snap);
    assert_eq!(actor.active_session().unwrap().session_id, 42);
    assert_eq!(actor.active_session().unwrap().run_no, 0);

    // Alt-Tab para navegador com `pause_on_focus_loss = false`: continua gravando sem criar pausa/run novo.
    clock.advance_secs(3);
    let alt_tab_effects = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: browser_snapshot(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(matches!(actor.state(), DaemonState::Recording(_)));
    assert!(alt_tab_effects.is_empty());
    assert_eq!(actor.active_session().unwrap().session_id, 42);
    assert_eq!(actor.active_session().unwrap().run_no, 0);

    // Minimizar a janela monitorada com `pause_when_minimized = true` pausa em `PauseReason::Minimized`.
    clock.advance_secs(2);
    let min_effects = actor.handle(DaemonEvent::TrackedWindowMinimized);
    assert!(matches!(actor.state(), DaemonState::Paused(_)));
    assert_eq!(
        actor.paused_session().unwrap().pause_reason,
        PauseReason::Minimized
    );
    assert!(min_effects.iter().any(|e| matches!(
        e,
        ActorEffect::InvalidateGeneration {
            reason: PauseReason::Minimized,
            ..
        }
    )));

    // Retorno ao jogo avança para `run_no = 1` na mesma sessão 42.
    clock.advance_secs(4);
    actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    assert_eq!(actor.active_session().unwrap().session_id, 42);
    assert_eq!(actor.active_session().unwrap().run_no, 1);

    // `SetConfig` sem mudança de mídia (ex.: alterar ganho de microfone ou allowlist)
    // não afeta o pipeline de mídia e preserva `session_id = 42` e `run_no = 1` intactos.
    let mut updated_cfg = cfg.clone();
    updated_cfg
        .apply_patch(
            1,
            ConfigPatch {
                allowlist: Some(vec!["fortunemill.exe".to_string()]),
                ..Default::default()
            },
        )
        .unwrap();
    updated_cfg.audio.mic_gain = 1.45;
    assert!(!cfg.affects_active_media_pipeline(&updated_cfg));

    actor
        .update_config_preserving_session(updated_cfg.clone())
        .unwrap();
    assert!(matches!(actor.state(), DaemonState::Recording(_)));
    assert_eq!(actor.active_session().unwrap().session_id, 42);
    assert_eq!(actor.active_session().unwrap().run_no, 1);

    // Alterar resolução/FPS/buffer_root É reconhecido como mudança de pipeline de mídia.
    let mut media_cfg = updated_cfg.clone();
    media_cfg.fps = 30;
    assert!(updated_cfg.affects_active_media_pipeline(&media_cfg));
}

/// Teste 2:
/// - `StoreIndex::query_timeline_page`, `ready_segments_summary` e `max_session_id` retornam
///   os segmentos reais selados e expõem os limites UTC para alargamento automático da janela.
#[test]
fn timeline_query_and_summary_expose_ready_segments_outside_initial_window() {
    let dir = unique_test_dir("timeline");
    let db_path = dir.join("index.sqlite");
    let managed = ManagedBufferRoot::initialize(&dir, Some("tl-test-uuid")).unwrap();
    let mut index = StoreIndex::open(&db_path).unwrap();
    let writer = SegmentWriter::new();

    let game = index
        .upsert_game("fortunemill.exe", "Fortune Mill")
        .unwrap();
    let (sps, pps) = default_synthetic_h264_sps_pps();
    let init_cfg = InitSegmentConfig {
        width: 1920,
        height: 1080,
        sps,
        pps,
        aac_audio_specific_config: default_synthetic_aac_asc(),
        aac_bitrate_bps: 128_000,
    };
    let hash_hex = init_cfg.compute_config_hash_hex();
    let hash_bytes = hex_to_32_bytes(&hash_hex).unwrap();

    // Sessão gravada 5 horas antes de `now_utc_ms` (fora da janela inicial de 2h).
    let old_base_utc = BASE_UTC_MS - 5 * 3_600 * 1_000;
    let session = index
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: managed.dir_string(),
            init_path: "s000001/init.mp4".to_string(),
            init_bytes: 0,
            started_utc_ms: old_base_utc,
            qpc_origin: 1_000_000,
            qpc_frequency: 10_000_000,
            width: 1920,
            height: 1080,
            config_hash: hash_hex,
        })
        .unwrap();
    writer
        .write_session_init(&mut index, session.session_id, &managed, &init_cfg)
        .unwrap();

    let tracks = build_synthetic_tracks(0, 5_000, 1);
    let published = writer
        .write_and_publish_fragment(
            &mut index,
            &managed,
            &PublishFragmentRequest {
                session_id: session.session_id,
                seq: 1,
                run_no: 0,
                break_reason: BreakReason::Initial,
                start_ms: 0,
                end_ms: 5_000,
                start_utc_ms: old_base_utc,
                end_utc_ms: old_base_utc + 5_000,
                source_mask: SOURCE_MASK_MAX,
                audio_trims: AudioTrimMap::default(),
                config_hash_sha256: hash_bytes,
                tracks,
                thumbnails: Vec::new(),
                awaiting_tail_export_ids: Vec::new(),
            },
        )
        .unwrap();

    assert_eq!(index.max_session_id().unwrap(), session.session_id as u64);
    let (count, latest_id, bounds) = index.ready_segments_summary().unwrap();
    assert_eq!(count, 1);
    assert_eq!(latest_id, published.segment_id);
    assert_eq!(bounds, Some((old_base_utc, old_base_utc + 5_000)));

    // Janela inicial estreita (últimas 2h) volta vazia...
    let narrow = index
        .query_timeline_page(
            BASE_UTC_MS - 2 * 3_600 * 1_000,
            BASE_UTC_MS + 60_000,
            None,
            128,
        )
        .unwrap();
    assert!(narrow.items.is_empty());

    // ...enquanto a janela alargada (`0..now+60s`) encontra imediatamente o segmento real.
    let widened = index
        .query_timeline_page(0, BASE_UTC_MS + 60_000, None, 128)
        .unwrap();
    assert_eq!(widened.items.len(), 1);
    assert_eq!(widened.items[0].segment.segment_id, published.segment_id);
    assert_eq!(widened.items[0].game_display_name, "Fortune Mill");
}

/// Teste 3:
/// - Sanitização e colisão de nomes legíveis de export (`_edicao`, `_2`, `_part01`).
/// - Export `SaveLast` com 2 trechos compatíveis (`BreakReason::Focus`) compacta em **1 arquivo** sem `_part01`.
/// - Export em `SplitByRunNo` com 2 trechos gera `_part01`/`_part02` e persiste ambos em `output_paths`.
#[test]
fn readable_export_filenames_single_compacted_save_last_and_multipart_paths() {
    // 3a) Sanitização de nomes de jogo para Windows.
    assert_eq!(
        sanitize_export_game_name("  Cyber: Punk / 2077*? <HD>|  ."),
        "Cyber Punk 2077 HD"
    );
    assert_eq!(sanitize_export_game_name("CON"), "CON_Clipe");
    assert_eq!(sanitize_export_game_name("   ...///   "), "Clipe");
    assert_eq!(
        format_export_timestamp_parts(2026, 4, 20, 9, 5, 7),
        "2026-04-20_09-05-07"
    );

    let dir = unique_test_dir("exports");
    let export_dir = dir.join("clips");
    fs::create_dir_all(&export_dir).unwrap();

    // 3b) Colisão de nomes e sufixo `_edicao`.
    let ts = "2026-04-20_21-30-00";
    let p1 = build_unique_export_path(&export_dir, "Fortune Mill", ExportMode::Mixed, ts);
    assert_eq!(
        p1.file_name().unwrap().to_string_lossy(),
        "Fortune Mill_2026-04-20_21-30-00.mp4"
    );
    fs::write(&p1, b"existing").unwrap();

    let p2 = build_unique_export_path(&export_dir, "Fortune Mill", ExportMode::Mixed, ts);
    assert_eq!(
        p2.file_name().unwrap().to_string_lossy(),
        "Fortune Mill_2026-04-20_21-30-00_2.mp4"
    );
    // Colisão detectada também quando existe arquivo multi-parte `_part01.mp4`.
    fs::write(
        export_dir.join("Fortune Mill_2026-04-20_21-30-00_2_part01.mp4"),
        b"part1",
    )
    .unwrap();
    let p3 = build_unique_export_path(&export_dir, "Fortune Mill", ExportMode::Mixed, ts);
    assert_eq!(
        p3.file_name().unwrap().to_string_lossy(),
        "Fortune Mill_2026-04-20_21-30-00_3.mp4"
    );

    let p_edit = build_unique_export_path(&export_dir, "Fortune Mill", ExportMode::Editing, ts);
    assert_eq!(
        p_edit.file_name().unwrap().to_string_lossy(),
        "Fortune Mill_2026-04-20_21-30-00_edicao.mp4"
    );

    // 3c) Execução real de remux: SaveLast multi-run com pausa deliberada (`Focus`) -> 1 arquivo (sem `_part01`)
    //     e `SplitByRunNo` -> `_part01`/`_part02` persistidos em `output_paths`.
    let db_path = dir.join("index.sqlite");
    let managed = ManagedBufferRoot::initialize(&dir, Some("exp-test-uuid")).unwrap();
    let mut index = StoreIndex::open(&db_path).unwrap();
    let writer = SegmentWriter::new();
    let game = index
        .upsert_game("fortunemill.exe", "Fortune Mill")
        .unwrap();
    let (sps, pps) = default_synthetic_h264_sps_pps();
    let init_cfg = InitSegmentConfig {
        width: 1920,
        height: 1080,
        sps,
        pps,
        aac_audio_specific_config: default_synthetic_aac_asc(),
        aac_bitrate_bps: 128_000,
    };
    let hash_hex = init_cfg.compute_config_hash_hex();
    let hash_bytes = hex_to_32_bytes(&hash_hex).unwrap();

    let session_id = index
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: managed.dir_string(),
            init_path: "s000001/init.mp4".to_string(),
            init_bytes: 0,
            started_utc_ms: BASE_UTC_MS,
            qpc_origin: 1_000_000,
            qpc_frequency: 10_000_000,
            width: 1920,
            height: 1080,
            config_hash: hash_hex,
        })
        .unwrap()
        .session_id;
    writer
        .write_session_init(&mut index, session_id, &managed, &init_cfg)
        .unwrap();

    let seg1 = writer
        .write_and_publish_fragment(
            &mut index,
            &managed,
            &PublishFragmentRequest {
                session_id,
                seq: 1,
                run_no: 0,
                break_reason: BreakReason::Initial,
                start_ms: 0,
                end_ms: 5_000,
                start_utc_ms: BASE_UTC_MS,
                end_utc_ms: BASE_UTC_MS + 5_000,
                source_mask: SOURCE_MASK_MAX,
                audio_trims: AudioTrimMap::default(),
                config_hash_sha256: hash_bytes,
                tracks: build_synthetic_tracks(0, 5_000, 1),
                thumbnails: Vec::new(),
                awaiting_tail_export_ids: Vec::new(),
            },
        )
        .unwrap();
    let seg2 = writer
        .write_and_publish_fragment(
            &mut index,
            &managed,
            &PublishFragmentRequest {
                session_id,
                seq: 2,
                run_no: 1,
                break_reason: BreakReason::Focus,
                start_ms: 10_000,
                end_ms: 15_000,
                start_utc_ms: BASE_UTC_MS + 10_000,
                end_utc_ms: BASE_UTC_MS + 15_000,
                source_mask: SOURCE_MASK_MAX,
                audio_trims: AudioTrimMap::default(),
                config_hash_sha256: hash_bytes,
                tracks: build_synthetic_tracks(10_000, 5_000, 2),
                thumbnails: Vec::new(),
                awaiting_tail_export_ids: Vec::new(),
            },
        )
        .unwrap();

    // SaveLast com CompactWithElst -> 1 único arquivo sem `_part01`.
    let single_target = export_dir.join("Fortune_Mill_2026-04-20_22-00-00.mp4");
    let exp_single = index
        .create_save_last_export(&CreateSaveLastParams {
            request_key: "save-last-single-compact".to_string(),
            session_id,
            game_name: "Fortune Mill".to_string(),
            in_ms: 0,
            out_ms: 15_000,
            mode: ExportMode::Mixed,
            local_path: single_target.to_string_lossy().into_owned(),
            created_utc_ms: BASE_UTC_MS + 16_000,
            ready_segment_ids: vec![seg1.segment_id, seg2.segment_id],
            tail_snapshot_path: None,
        })
        .unwrap();
    index
        .promote_awaiting_tail_to_queued(exp_single.export_id, None, &[], BASE_UTC_MS + 16_500)
        .unwrap();
    let report_single = execute_queued_export_job(
        &mut index,
        &managed,
        exp_single.export_id,
        MultiRunStrategy::CompactWithElst,
        None,
        BASE_UTC_MS + 17_000,
    )
    .unwrap();
    assert_eq!(report_single.files.len(), 1);
    assert_eq!(report_single.files[0].path, single_target);
    assert!(single_target.exists());
    assert!(!single_target.to_string_lossy().contains("_part01"));

    let outcome_single = index
        .get_export_outcome(exp_single.export_id)
        .unwrap()
        .unwrap();
    assert_eq!(outcome_single.export.state, ExportDbState::LocalReady);
    assert_eq!(
        outcome_single.resolved_output_paths(),
        vec![single_target.to_string_lossy().into_owned()]
    );

    // SplitByRunNo explícito -> 2 arquivos (`_part01` e `_part02`) persistidos em `output_paths`.
    let split_base = export_dir.join("Fortune_Mill_2026-04-20_22-01-00.mp4");
    let exp_split = index
        .create_save_last_export(&CreateSaveLastParams {
            request_key: "save-last-split-two-parts".to_string(),
            session_id,
            game_name: "Fortune Mill".to_string(),
            in_ms: 0,
            out_ms: 15_000,
            mode: ExportMode::Mixed,
            local_path: split_base.to_string_lossy().into_owned(),
            created_utc_ms: BASE_UTC_MS + 18_000,
            ready_segment_ids: vec![seg1.segment_id, seg2.segment_id],
            tail_snapshot_path: None,
        })
        .unwrap();
    index
        .promote_awaiting_tail_to_queued(exp_split.export_id, None, &[], BASE_UTC_MS + 18_500)
        .unwrap();
    let report_split = execute_queued_export_job(
        &mut index,
        &managed,
        exp_split.export_id,
        MultiRunStrategy::SplitByRunNo,
        None,
        BASE_UTC_MS + 19_000,
    )
    .unwrap();
    assert_eq!(report_split.files.len(), 2);
    assert!(report_split.files[0].path.exists());
    assert!(report_split.files[1].path.exists());
    assert!(report_split.files[0]
        .path
        .to_string_lossy()
        .ends_with("_part01.mp4"));
    assert!(report_split.files[1]
        .path
        .to_string_lossy()
        .ends_with("_part02.mp4"));

    let outcome_split = index
        .get_export_outcome(exp_split.export_id)
        .unwrap()
        .unwrap();
    assert_eq!(outcome_split.resolved_output_paths().len(), 2);
    assert_eq!(
        outcome_split.resolved_output_paths()[0],
        report_split.files[0].path.to_string_lossy()
    );
    assert_eq!(
        outcome_split.resolved_output_paths()[1],
        report_split.files[1].path.to_string_lossy()
    );
}

/// Teste 4:
/// - Conversão linear -> dBFS, faixas verde/amarelo/vermelho (`CLIP!`), silêncio `< -60 dBFS`,
///   aplicação ao vivo de `mic_gain` e `mic_muted`, retenção e decaimento do peak-hold.
#[test]
fn microphone_vu_meter_math_gain_mute_clip_and_peak_hold() {
    assert_eq!(apply_mic_gain_and_mute(0.5, 1.5, true), 0.0);
    assert!((apply_mic_gain_and_mute(0.5, 1.5, false) - 0.75).abs() < 1e-6);

    assert!(linear_to_dbfs(0.0).is_infinite());
    assert!((linear_to_dbfs(1.0) - 0.0).abs() < 1e-5);
    assert!((linear_to_dbfs(0.5) - (-6.0206)).abs() < 0.02);

    assert_eq!(classify_vu_band(-70.0), VuBand::Silence);
    assert_eq!(classify_vu_band(-18.0), VuBand::Green);
    assert_eq!(classify_vu_band(-5.0), VuBand::Yellow);
    assert_eq!(classify_vu_band(-0.5), VuBand::Red);

    assert_eq!(format_dbfs_readout(-65.0), "Silêncio");
    assert_eq!(format_dbfs_readout(-12.34), "-12.3 dBFS");
    assert_eq!(dbfs_to_normalized(-60.0), 0.0);
    assert_eq!(dbfs_to_normalized(0.0), 1.0);

    let mut vu = MicVuMeterState::new();
    // Sinal moderado (-12 dBFS aprox., linear ~0.25) com ganho 1.0 -> faixa verde.
    vu.update(0.25, 1.0, false, 50);
    assert_eq!(vu.band(), VuBand::Green);
    assert!(!vu.is_clipping());
    let green_peak = vu.peak_hold_dbfs;

    // Aumentar ganho no rascunho (2.0x) sobre sinal 0.5 -> linear 1.0 -> 0 dBFS -> `CLIP!`.
    vu.update(0.5, 2.0, false, 50);
    assert_eq!(vu.band(), VuBand::Red);
    assert!(vu.is_clipping());
    assert!(vu.peak_hold_dbfs > green_peak);

    // Mutar no rascunho -> leitura imediata "Silêncio", mas peak-hold retém durante VU_PEAK_HOLD_MS.
    vu.update(0.5, 2.0, true, 100);
    assert_eq!(vu.readout(), "Silêncio");
    assert!(vu.peak_hold_dbfs >= -1.0);
    assert!(vu.is_clipping()); // badge CLIP! mantido por VU_CLIP_HOLD_MS

    // Após exceder VU_PEAK_HOLD_MS e VU_CLIP_HOLD_MS, o peak-hold decai e CLIP! desliga.
    vu.update(0.0, 1.0, false, VU_PEAK_HOLD_MS + VU_CLIP_HOLD_MS + 500);
    assert!(!vu.is_clipping());
    assert!(vu.peak_hold_dbfs < -5.0);
}

/// Teste 5:
/// - Compatibilidade retroativa de `config.json` legado sem `pause_when_minimized` e `pause_on_focus_loss`.
#[test]
fn legacy_config_json_deserializes_with_safe_pause_policy_defaults() {
    let legacy_json = r#"{
        "revision": 5,
        "buffer_root": "E:\\Izanagi",
        "export_root": "E:\\Clips",
        "max_width": 1920,
        "max_height": 1080,
        "fps": 60,
        "video_bitrate_bps": 12000000,
        "aac_bitrate_bps": 128000,
        "retention_secs": 1800,
        "max_buffer_bytes": 10000000000,
        "min_free_reserve_bytes": 5000000000,
        "pause_resource_release_ms": 10000,
        "stability_ms": 750,
        "reconcile_interval_ms": 1000,
        "strict_mode": true,
        "auto_record_on_start": true,
        "allow_software_h264": false,
        "ultrawide_16_9_crop": false,
        "audio": {
            "microphone_enabled": true,
            "game_gain": 1.0,
            "discord_gain": 1.0,
            "mic_gain": 1.0,
            "game_muted": false,
            "discord_muted": false,
            "mic_muted": false
        },
        "allowlist": ["fortunemill.exe"],
        "blocklist": [],
        "known_catalog": []
    }"#;

    let cfg: AppConfig =
        serde_json::from_str(legacy_json).expect("config.json legado deve desserializar");
    assert_eq!(cfg.revision, 5);
    assert!(cfg.strict_mode);
    assert!(cfg.auto_record_on_start);
    assert!(
        cfg.pause_when_minimized,
        "pause_when_minimized deve assumir true por padrão em configs legados"
    );
    assert!(
        !cfg.pause_on_focus_loss,
        "pause_on_focus_loss deve assumir false por padrão em configs legados"
    );
}
