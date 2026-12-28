use izanagi::daemon::actor::{
    ActorEffect, BreakReason, CaptureReadiness, DaemonActor, DaemonEvent, DaemonState,
};
use izanagi::daemon::clock::{Clock, FakeClock, HNS_PER_SECOND};
use izanagi::daemon::config::AppConfig;
use izanagi::detect::{
    CatalogGameRule, ForegroundWindowSnapshot, GameIdentity, ModuleProbeStatus, MonitorGeometry,
    ProcessRuntimeIdentity, RectPx, WindowStyleFlags,
};
use izanagi::encode::{EncodedAacPacket, AUDIO_TRACK_IDS};
use izanagi::ipc::{
    execute_queued_export_job, finalize_save_last_with_open_tail, IpcCommand, IpcEnvelope,
    IpcErrorCode, IpcResponsePayload, IpcRouter, IpcSessionState,
};
use izanagi::media::{
    compute_co64_and_mdat_layout, default_synthetic_aac_asc, default_synthetic_h264_sps_pps,
    execute_remux_plan, hex_to_32_bytes, inspect_exported_mp4, plan_remux_selection,
    pts_90k_to_48k, publish_sealed_five_track_segment, read_fragment_sample_index, sha256_hex,
    AudioFragmentSegmenter, AudioTrimMap, FragmentSample, InitSegmentConfig, MultiRunStrategy,
    RemuxError, RemuxSourceFragment, TrackAudioTrim, TrackFragmentData, VideoAssemblerConfig,
    VideoFragmentAssembler, SAMPLE_FLAG_NON_SYNC, SAMPLE_FLAG_SYNC_IDR, SOURCE_MASK_MAX,
    TRACK_ID_DISCORD_AUDIO, TRACK_ID_GAME_AUDIO, TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO,
    TRACK_ID_VIDEO,
};
use izanagi::store::{
    recover_store, CreateSaveLastParams, ExportDbState, ExportMode, FakeVolumeSpaceProvider,
    ManagedBufferRoot, NewSessionParams, PublishFragmentRequest, RecoveryOptions, RetentionEngine,
    SaveLastTailSnapshotRequest, SegmentWriter, StoreError, StoreIndex, MAX_TAIL_SNAPSHOT_BYTES,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_test_dir(label: &str) -> PathBuf {
    let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "izanagi-b8-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn make_avcc_sample(is_idr: bool, tag: u32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(20);
    let nal_len: u32 = 16;
    payload.extend_from_slice(&nal_len.to_be_bytes());
    let nal_header = if is_idr { 0x65u8 } else { 0x41u8 };
    payload.push(nal_header);
    payload.extend_from_slice(&tag.to_be_bytes());
    for i in 0..11u8 {
        payload.push(nal_header ^ i ^ (tag as u8));
    }
    payload
}

fn make_annex_b_idr_with_sps_pps(sps: &[u8], pps: &[u8], tag: u32) -> Vec<u8> {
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

fn make_annex_b_p_frame(tag: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 0, 1, 0x41]);
    out.extend_from_slice(&tag.to_be_bytes());
    out.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    out
}

fn make_aac_payload(track_id: u32, frame_idx: u32) -> Vec<u8> {
    let mut out = vec![0x21u8, track_id as u8];
    out.extend_from_slice(&frame_idx.to_be_bytes());
    for i in 0..18u8 {
        out.push(((track_id as u8).wrapping_mul(31)) ^ (frame_idx as u8) ^ i);
    }
    out
}

/// Constrói um fragmento de 5 trilhas sintético (60 fps vídeo com IDR a cada `idr_interval_frames`,
/// 4 trilhas AAC-LC 48 kHz de 1024 amostras cada) começando em `start_ms` por `duration_ms`.
fn build_five_track_segment_tracks(
    start_ms: u64,
    duration_ms: u64,
    idr_interval_frames: usize,
    seed: u32,
) -> Vec<TrackFragmentData> {
    let base_video_90k = start_ms * 90;
    let frame_dur_90k: u32 = 1500; // 60 fps
    let frame_count = ((duration_ms * 90) / u64::from(frame_dur_90k)) as usize;

    let mut video_samples = Vec::with_capacity(frame_count);
    for i in 0..frame_count {
        let is_idr = i % idr_interval_frames == 0;
        let tag = seed.wrapping_mul(10_000).wrapping_add(i as u32);
        video_samples.push(FragmentSample {
            duration: frame_dur_90k,
            flags: if is_idr {
                SAMPLE_FLAG_SYNC_IDR
            } else {
                SAMPLE_FLAG_NON_SYNC
            },
            data: make_avcc_sample(is_idr, tag),
        });
    }

    let base_audio_48k = pts_90k_to_48k(base_video_90k);
    let end_audio_48k = pts_90k_to_48k(base_video_90k + (frame_count as u64) * u64::from(frame_dur_90k));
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
            let tag = seed.wrapping_mul(10_000).wrapping_add(i as u32);
            samples.push(FragmentSample {
                duration: aac_dur,
                flags: SAMPLE_FLAG_SYNC_IDR,
                data: make_aac_payload(track_id, tag),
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

struct TestSessionFixture {
    _root_dir: PathBuf,
    db_path: PathBuf,
    managed_root: ManagedBufferRoot,
    index: StoreIndex,
    writer: SegmentWriter,
    session_id: i64,
    init_abs: PathBuf,
    config_hash_bytes: [u8; 32],
    base_utc_ms: i64,
}

fn setup_session_fixture(label: &str) -> TestSessionFixture {
    let root_dir = unique_test_dir(label);
    let db_path = root_dir.join("izanagi-index.sqlite");
    let managed_root =
        ManagedBufferRoot::initialize(&root_dir, Some("b8-test-uuid")).expect("init buffer root");
    let mut index = StoreIndex::open(&db_path).expect("open sqlite");
    let writer = SegmentWriter::new();
    let game = index
        .upsert_game("valorant.exe", "VALORANT")
        .expect("upsert game");

    let (sps, pps) = default_synthetic_h264_sps_pps();
    let init_cfg = InitSegmentConfig {
        width: 1920,
        height: 1080,
        sps,
        pps,
        aac_audio_specific_config: default_synthetic_aac_asc(),
        aac_bitrate_bps: 128_000,
    };
    let config_hash_hex = init_cfg.compute_config_hash_hex();
    let config_hash_bytes = hex_to_32_bytes(&config_hash_hex).expect("hex32");
    let base_utc_ms = 1_750_000_000_000i64;

    let session_id = index
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: managed_root.dir_string(),
            init_path: "s000001/init.mp4".to_string(),
            init_bytes: 0,
            started_utc_ms: base_utc_ms,
            qpc_origin: 1_000_000,
            qpc_frequency: 10_000_000,
            width: 1920,
            height: 1080,
            config_hash: config_hash_hex,
        })
        .expect("create session")
        .session_id;

    let written_init = writer
        .write_session_init(&mut index, session_id, &managed_root, &init_cfg)
        .expect("write init.mp4");

    TestSessionFixture {
        _root_dir: root_dir,
        db_path,
        managed_root,
        index,
        writer,
        session_id,
        init_abs: written_init.abs_path,
        config_hash_bytes,
        base_utc_ms,
    }
}

fn publish_synthetic_segment(
    fx: &mut TestSessionFixture,
    seq: u32,
    run_no: u32,
    break_reason: BreakReason,
    start_ms: u64,
    duration_ms: u64,
    idr_interval_frames: usize,
    audio_trims: AudioTrimMap,
) -> (i64, PathBuf) {
    let tracks = build_five_track_segment_tracks(start_ms, duration_ms, idr_interval_frames, seq);
    let end_ms = start_ms + duration_ms;
    let published = fx
        .writer
        .write_and_publish_fragment(
            &mut fx.index,
            &fx.managed_root,
            &PublishFragmentRequest {
                session_id: fx.session_id,
                seq,
                run_no,
                break_reason,
                start_ms,
                end_ms,
                start_utc_ms: fx.base_utc_ms + start_ms as i64,
                end_utc_ms: fx.base_utc_ms + end_ms as i64,
                source_mask: SOURCE_MASK_MAX,
                audio_trims,
                config_hash_sha256: fx.config_hash_bytes,
                tracks,
                thumbnails: Vec::new(),
                awaiting_tail_export_ids: Vec::new(),
            },
        )
        .expect("publish segment");
    (published.segment_id, published.abs_path)
}

fn collect_expected_sample_hashes(
    sources: &[RemuxSourceFragment],
    track_id: u32,
    start_pts_track: u64,
    end_pts_track: u64,
) -> Vec<String> {
    let mut hashes = Vec::new();
    for (idx, src) in sources.iter().enumerate() {
        let raw = fs::read(&src.path).expect("read source m4s");
        let indexed = read_fragment_sample_index(&src.path, idx).expect("index m4s");
        if let Some(tf) = indexed.tracks.get(&track_id) {
            for s in &tf.samples {
                let s_end = s.pts_track + u64::from(s.duration);
                if s_end > start_pts_track && s.pts_track < end_pts_track {
                    let off = s.file_offset as usize;
                    let sz = s.size as usize;
                    hashes.push(sha256_hex(&raw[off..off + sz]));
                }
            }
        }
    }
    hashes
}

#[test]
fn remux_mixed_and_editing_modes_match_source_payload_hashes_strip_uuid_and_enforce_tkhd() {
    let mut fx = setup_session_fixture("mixed-editing");
    let mut sources = Vec::new();

    for seq in 1..=3u32 {
        let start_ms = u64::from(seq - 1) * 5_000;
        let (seg_id, path) = publish_synthetic_segment(
            &mut fx,
            seq,
            1,
            BreakReason::Initial,
            start_ms,
            5_000,
            60, // 1 IDR por segundo
            AudioTrimMap::default(),
        );
        sources.push(RemuxSourceFragment {
            segment_id: Some(seg_id),
            seq,
            run_no: 1,
            break_reason: BreakReason::Initial,
            start_ms,
            end_ms: start_ms + 5_000,
            audio_trims: AudioTrimMap::default(),
            path,
            is_tail_snapshot: false,
        });
    }

    let out_dir = unique_test_dir("mixed-editing-out");

    // 1) Modo Exportar Clipe (Mixado): trilha 1 vídeo + trilha 5 áudio Mix.
    let mixed_plan = plan_remux_selection(
        &fx.init_abs,
        &sources,
        2_000,
        12_000,
        ExportMode::Mixed,
        MultiRunStrategy::CompactWithElst,
    )
    .expect("plan mixed");
    assert_eq!(mixed_plan.summary.actual_in_ms, 2_000);
    assert_eq!(mixed_plan.summary.actual_out_ms, 12_000);

    let mixed_path = out_dir.join("clip_mixed.mp4");
    let mixed_report =
        execute_remux_plan(&mixed_plan, &mixed_path, None).expect("execute mixed remux");
    assert_eq!(mixed_report.encoder_calls, 0);
    assert_eq!(mixed_report.files.len(), 1);

    let mixed_info = inspect_exported_mp4(&mixed_path).expect("inspect mixed mp4");
    assert_eq!(mixed_info.top_level_boxes, vec![*b"ftyp", *b"moov", *b"mdat"]);
    assert!(mixed_info.moov_before_mdat);
    assert!(!mixed_info.has_uuid_box);
    assert_eq!(mixed_info.tracks.len(), 2);

    assert_eq!(mixed_info.tracks[0].handler_type, *b"vide");
    assert_eq!(mixed_info.tracks[0].tkhd_flags, 0x000003);
    assert_eq!(mixed_info.tracks[0].alternate_group, 0);
    assert!(mixed_info.tracks[0].uses_co64);

    assert_eq!(mixed_info.tracks[1].handler_type, *b"soun");
    assert_eq!(mixed_info.tracks[1].handler_name, "Mix");
    assert_eq!(mixed_info.tracks[1].tkhd_flags, 0x000003);
    assert_eq!(mixed_info.tracks[1].alternate_group, 0);
    assert!(mixed_info.tracks[1].uses_co64);

    // Verifica byte-a-byte (SHA-256) que cada amostra de vídeo e áudio Mix é idêntica aos `.m4s`.
    let expected_video_hashes =
        collect_expected_sample_hashes(&sources, TRACK_ID_VIDEO, 2_000 * 90, 12_000 * 90);
    assert_eq!(mixed_info.tracks[0].sample_payload_sha256s, expected_video_hashes);

    let expected_mix_hashes = collect_expected_sample_hashes(
        &sources,
        TRACK_ID_MIX_AUDIO,
        pts_90k_to_48k(2_000 * 90),
        pts_90k_to_48k(12_000 * 90),
    );
    assert_eq!(mixed_info.tracks[1].sample_payload_sha256s, expected_mix_hashes);

    // 2) Modo Exportar para Edição (Multifaixa): vídeo + Jogo, Discord e Microfone separados.
    let edit_plan = plan_remux_selection(
        &fx.init_abs,
        &sources,
        2_000,
        12_000,
        ExportMode::Editing,
        MultiRunStrategy::CompactWithElst,
    )
    .expect("plan editing");
    let edit_path = out_dir.join("clip_editing.mp4");
    let edit_report =
        execute_remux_plan(&edit_plan, &edit_path, None).expect("execute editing remux");
    assert_eq!(edit_report.encoder_calls, 0);

    let edit_info = inspect_exported_mp4(&edit_path).expect("inspect editing mp4");
    assert_eq!(edit_info.top_level_boxes, vec![*b"ftyp", *b"moov", *b"mdat"]);
    assert!(edit_info.moov_before_mdat);
    assert!(!edit_info.has_uuid_box);
    assert_eq!(edit_info.tracks.len(), 4);

    let expected_audio_meta = [
        (1usize, TRACK_ID_GAME_AUDIO, "Jogo"),
        (2usize, TRACK_ID_DISCORD_AUDIO, "Discord"),
        (3usize, TRACK_ID_MIC_AUDIO, "Microfone"),
    ];
    for &(trk_idx, src_tid, label) in &expected_audio_meta {
        let trk = &edit_info.tracks[trk_idx];
        assert_eq!(trk.handler_type, *b"soun");
        assert_eq!(trk.handler_name, label);
        assert_eq!(trk.tkhd_flags, 0x000003);
        assert_eq!(trk.alternate_group, 0);
        assert!(trk.uses_co64);

        let expected_hashes = collect_expected_sample_hashes(
            &sources,
            src_tid,
            pts_90k_to_48k(2_000 * 90),
            pts_90k_to_48k(12_000 * 90),
        );
        assert_eq!(trk.sample_payload_sha256s, expected_hashes);
    }
    assert_eq!(edit_info.tracks[0].sample_payload_sha256s, expected_video_hashes);
}

#[test]
fn plan_export_snaps_to_previous_or_equal_idr_and_rejects_expired_idr() {
    let mut fx = setup_session_fixture("idr-snap");
    // 7 segmentos de 5 s (0..35 s), 60 fps com IDR a cada 1 s (60 quadros).
    for seq in 1..=7u32 {
        let start_ms = u64::from(seq - 1) * 5_000;
        let _ = publish_synthetic_segment(
            &mut fx,
            seq,
            1,
            BreakReason::Initial,
            start_ms,
            5_000,
            60,
            AudioTrimMap::default(),
        );
    }

    let clock = Arc::new(FakeClock::new_10mhz(fx.base_utc_ms));
    let allow_exit = Arc::new(AtomicBool::new(false));
    let router = IpcRouter::new("secret", Some(fx.index), clock, allow_exit)
        .with_managed_root(fx.managed_root.clone());

    let mut sess = IpcSessionState::new(4242);
    let hello = router.handle_envelope(
        IpcEnvelope {
            id: 1,
            command: IpcCommand::Hello {
                protocol_version: izanagi::PROTOCOL_VERSION,
                auth_token: "secret".to_string(),
            },
        },
        &mut sess,
    );
    assert!(matches!(hello.payload, IpcResponsePayload::HelloAck { .. }));

    // Exemplo exato da seção 8.1: pedido [12.500, 30.200) ajusta início ao IDR anterior (12.000).
    let out_dir = unique_test_dir("idr-snap-out");
    let resp = router.handle_envelope(
        IpcEnvelope {
            id: 2,
            command: IpcCommand::PlanExport {
                session_id: fx.session_id,
                game_name: "VALORANT".to_string(),
                in_ms: 12_500,
                out_ms: 30_200,
                mode: ExportMode::Mixed,
                local_path: out_dir.join("snap.mp4").to_string_lossy().to_string(),
                strategy: MultiRunStrategy::CompactWithElst,
                request_key: Some("req-idr-snap-1".to_string()),
                ttl_ms: None,
            },
        },
        &mut sess,
    );

    let (export_id, actual_in_ms, actual_out_ms, pinned) = match resp.payload {
        IpcResponsePayload::ExportPlanned {
            export_id,
            actual_in_ms,
            actual_out_ms,
            pinned_segment_ids,
            ..
        } => (export_id, actual_in_ms, actual_out_ms, pinned_segment_ids),
        other => panic!("esperava ExportPlanned, recebeu {other:?}"),
    };
    assert_eq!(actual_in_ms, 12_000);
    assert_eq!(actual_out_ms, 30_200);
    assert!(!pinned.is_empty());

    // Libera o plano e remove o segmento 1 ([0, 5000)) simulando evicção FIFO.
    let rel = router.handle_envelope(
        IpcEnvelope {
            id: 3,
            command: IpcCommand::ReleasePlan { export_id },
        },
        &mut sess,
    );
    assert!(matches!(
        rel.payload,
        IpcResponsePayload::PlanReleased { deleted: true, .. }
    ));

    router
        .with_store(|index, _| {
            let deleting = index
                .select_and_mark_deleting_oldest(&[], None)
                .expect("select oldest")
                .expect("segment 1");
            index
                .finalize_deleted_segment(deleting.segment_id)
                .expect("finalize deleted seg 1");
        })
        .expect("with_store");

    // Pedir [2.500, 8.000) após evicção do segmento 1 deve falhar com Expired (IDR inicial expirou).
    let expired_resp = router.handle_envelope(
        IpcEnvelope {
            id: 4,
            command: IpcCommand::PlanExport {
                session_id: fx.session_id,
                game_name: "VALORANT".to_string(),
                in_ms: 2_500,
                out_ms: 8_000,
                mode: ExportMode::Mixed,
                local_path: out_dir.join("expired.mp4").to_string_lossy().to_string(),
                strategy: MultiRunStrategy::CompactWithElst,
                request_key: None,
                ttl_ms: None,
            },
        },
        &mut sess,
    );
    assert_eq!(expired_resp.error_code(), Some(IpcErrorCode::Expired));
}

#[test]
fn multi_run_pause_compacts_with_elst_v1_and_audio_trims_and_supports_split_by_run_fallback() {
    let mut fx = setup_session_fixture("multi-run");

    let run1_trims = AudioTrimMap {
        game: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 256,
        },
        discord: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 256,
        },
        mic: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 256,
        },
        mix: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 256,
        },
    };
    let run2_trims = AudioTrimMap {
        game: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 512,
        },
        discord: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 512,
        },
        mic: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 512,
        },
        mix: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 512,
        },
    };

    // run 1: [0, 5_000) | pausa deliberada (Paused(A)) de 10 s | run 2: [15_000, 20_000)
    let (seg1, path1) = publish_synthetic_segment(
        &mut fx,
        1,
        1,
        BreakReason::Initial,
        0,
        5_000,
        60,
        run1_trims,
    );
    let (seg2, path2) = publish_synthetic_segment(
        &mut fx,
        2,
        2,
        BreakReason::Focus,
        15_000,
        5_000,
        60,
        run2_trims,
    );

    let sources = vec![
        RemuxSourceFragment {
            segment_id: Some(seg1),
            seq: 1,
            run_no: 1,
            break_reason: BreakReason::Initial,
            start_ms: 0,
            end_ms: 5_000,
            audio_trims: run1_trims,
            path: path1.clone(),
            is_tail_snapshot: false,
        },
        RemuxSourceFragment {
            segment_id: Some(seg2),
            seq: 2,
            run_no: 2,
            break_reason: BreakReason::Focus,
            start_ms: 15_000,
            end_ms: 20_000,
            audio_trims: run2_trims,
            path: path2.clone(),
            is_tail_snapshot: false,
        },
    ];

    let out_dir = unique_test_dir("multi-run-out");

    // 1) Compactação contínua com `edts/elst` v1 + `audio_trim_json`.
    let compact_plan = plan_remux_selection(
        &fx.init_abs,
        &sources,
        1_000,
        19_000,
        ExportMode::Mixed,
        MultiRunStrategy::CompactWithElst,
    )
    .expect("plan compact multi-run");
    assert_eq!(compact_plan.summary.runs.len(), 2);
    assert_eq!(compact_plan.summary.compacted_pause_ms, 10_000);

    let compact_out = out_dir.join("compacted.mp4");
    let compact_report =
        execute_remux_plan(&compact_plan, &compact_out, None).expect("execute compacted");
    assert_eq!(compact_report.files.len(), 1);
    assert_eq!(compact_report.files[0].run_nos, vec![1, 2]);

    let info = inspect_exported_mp4(&compact_out).expect("inspect compacted");
    assert!(!info.has_uuid_box);
    assert!(info.moov_before_mdat);
    // Duração do filme = 4 s (run 1: 1..5s) + 4 s (run 2: 15..19s) = 8 s = 720_000 ticks 90 kHz (pausa de 10 s compactada!).
    assert_eq!(info.movie_duration, 8_000 * 90);
    // Vídeo tem 2 entradas elst (run 1 e run 2); áudio tem >= 2 entradas elst com media_time >= 1024 (trim MDCT aplicado!).
    assert_eq!(info.tracks[0].elst_entry_count, 2);
    assert!(info.tracks[1].elst_entry_count >= 2);
    let first_audio_media_time = info.tracks[1]
        .elst_entries
        .iter()
        .find(|(_, mt)| *mt >= 0)
        .map(|(_, mt)| *mt)
        .expect("non-empty audio edit");
    assert!(
        first_audio_media_time >= 1024,
        "esperava priming trim >= 1024 aplicado em elst, obteve {first_audio_media_time}"
    );

    // 2) Modo dividido por `run_no` (fallback B8 pronto para homologação B10).
    let split_plan = plan_remux_selection(
        &fx.init_abs,
        &sources,
        1_000,
        19_000,
        ExportMode::Editing,
        MultiRunStrategy::SplitByRunNo,
    )
    .expect("plan split multi-run");
    let split_base = out_dir.join("split_clip.mp4");
    let split_report = execute_remux_plan(&split_plan, &split_base, None).expect("execute split");
    assert_eq!(split_report.files.len(), 2);
    assert_eq!(split_report.files[0].run_nos, vec![1]);
    assert_eq!(split_report.files[1].run_nos, vec![2]);
    assert!(split_report.files[0]
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with("_part01.mp4"));
    assert!(split_report.files[1]
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with("_part02.mp4"));

    for artifact in &split_report.files {
        let part_info = inspect_exported_mp4(&artifact.path).expect("inspect split part");
        assert!(!part_info.has_uuid_box);
        assert!(part_info.moov_before_mdat);
        assert_eq!(part_info.tracks.len(), 4);
        assert_eq!(part_info.tracks[0].elst_entry_count, 1);
        for trk in &part_info.tracks {
            assert_eq!(trk.tkhd_flags, 0x000003);
            assert_eq!(trk.alternate_group, 0);
            assert!(trk.uses_co64);
        }
    }

    // 3) Quebra não deliberada (`BreakReason::Loss`) recusa CompactWithElst e funciona com SplitByRunNo.
    let mut loss_sources = sources;
    loss_sources[1].break_reason = BreakReason::Loss;
    let err = plan_remux_selection(
        &fx.init_abs,
        &loss_sources,
        1_000,
        19_000,
        ExportMode::Mixed,
        MultiRunStrategy::CompactWithElst,
    )
    .expect_err("Loss deve recusar junção contínua");
    assert!(matches!(err, RemuxError::IncompatibleMultiRun(_)));

    let split_loss = plan_remux_selection(
        &fx.init_abs,
        &loss_sources,
        1_000,
        19_000,
        ExportMode::Mixed,
        MultiRunStrategy::SplitByRunNo,
    )
    .expect("Loss deve ser aceito em SplitByRunNo");
    assert_eq!(split_loss.summary.runs.len(), 2);
}

#[test]
fn co64_and_mdat_largesize_handles_files_above_4gib_and_cancellation_cleans_part() {
    // 1) Layout 64-bit acima de 4 GiB: 5 chunks de 1 GiB -> 5 GiB > u32::MAX.
    let one_gib: u64 = 1024 * 1024 * 1024;
    let layout = compute_co64_and_mdat_layout(32, 4096, &[one_gib; 5]).expect("layout > 4GiB");
    assert!(layout.uses_largesize);
    assert_eq!(layout.mdat_header_len, 16);
    assert_eq!(layout.mdat_total_size, 16 + 5 * one_gib);
    assert_eq!(layout.chunk_offsets.len(), 5);
    assert!(layout.chunk_offsets[4] > u64::from(u32::MAX));

    // Layout abaixo de 4 GiB usa cabeçalho mdat de 8 bytes, mantendo co64 de 64 bits.
    let small = compute_co64_and_mdat_layout(32, 4096, &[1024, 2048]).expect("small layout");
    assert!(!small.uses_largesize);
    assert_eq!(small.mdat_header_len, 8);
    assert_eq!(small.mdat_total_size, 8 + 3072);

    // 2) Cancelamento limpa `.part`, não gera saída final e libera todos os pins no SQLite.
    let mut fx = setup_session_fixture("cancel-remux");
    let (seg1, _path1) = publish_synthetic_segment(
        &mut fx,
        1,
        1,
        BreakReason::Initial,
        0,
        5_000,
        60,
        AudioTrimMap::default(),
    );

    let out_dir = unique_test_dir("cancel-out");
    let out_path = out_dir.join("cancelled.mp4");
    let rec = fx
        .index
        .create_save_last_export(&CreateSaveLastParams {
            request_key: "req-cancel-job".to_string(),
            session_id: fx.session_id,
            game_name: "VALORANT".to_string(),
            in_ms: 0,
            out_ms: 5_000,
            mode: ExportMode::Mixed,
            local_path: out_path.to_string_lossy().to_string(),
            created_utc_ms: fx.base_utc_ms + 5_000,
            ready_segment_ids: vec![seg1],
            tail_snapshot_path: None,
        })
        .expect("create job");
    fx.index
        .promote_awaiting_tail_to_queued(rec.export_id, None, &[], fx.base_utc_ms + 5_100)
        .expect("promote queued");
    assert_eq!(fx.index.list_active_pins().unwrap().len(), 1);

    let cancel_flag = AtomicBool::new(true);
    let res = execute_queued_export_job(
        &mut fx.index,
        &fx.managed_root,
        rec.export_id,
        MultiRunStrategy::CompactWithElst,
        Some(&cancel_flag),
        fx.base_utc_ms + 5_200,
    );
    assert!(matches!(res, Err(RemuxError::Cancelled)));
    assert!(!out_path.exists());
    assert!(!out_dir.join("cancelled.mp4.part").exists());

    let after = fx.index.get_export(rec.export_id).unwrap().unwrap();
    assert_eq!(after.state, ExportDbState::Cancelled);
    assert!(
        fx.index.list_active_pins().unwrap().is_empty(),
        "pins devem ser liberados ao cancelar"
    );
}

#[test]
fn save_last_tail_snapshot_enforces_32mib_persists_awaiting_tail_and_survives_recovery_without_truncation()
{
    // 1) Valida que o DaemonActor fixa `t_click` imediatamente via SessionClock monotônico.
    let fake_clock = Arc::new(FakeClock::new_10mhz(1_750_000_000_000));
    let mut cfg = AppConfig::default();
    cfg.buffer_root = PathBuf::from("C:\\IzanagiTest\\Buffer");
    cfg.export_root = PathBuf::from("C:\\IzanagiTest\\Clips");
    cfg.known_catalog
        .push(CatalogGameRule::new("C:\\Games\\Valorant\\valorant.exe", "VALORANT"));
    cfg.normalize();
    let mut actor = DaemonActor::new(Arc::clone(&fake_clock) as Arc<dyn Clock>, cfg)
        .expect("create actor");
    let _ = actor.handle(DaemonEvent::Arm);

    let snap = ForegroundWindowSnapshot {
        runtime: ProcessRuntimeIdentity {
            hwnd: 0xDEAD_BEEF,
            pid: 9001,
            process_creation_time_100ns: 123_456,
        },
        persistent_identity: Some(GameIdentity::from_exe_path(
            "C:\\Games\\Valorant\\valorant.exe",
            "VALORANT",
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
    };
    let _ = actor.handle(DaemonEvent::ForegroundChanged {
        snapshot: snap.clone(),
        readiness: CaptureReadiness::all_ready(),
    });
    fake_clock.advance_ms(3_500);
    let _ = actor.handle(DaemonEvent::Reconcile {
        foreground: Some(snap),
        tracked_process_alive: true,
        readiness: CaptureReadiness::all_ready(),
    });
    assert!(matches!(actor.state(), DaemonState::Recording(_)));

    // Avança 7,5 s de gravação e aciona SaveLast(30s).
    fake_clock.advance_ms(7_500);
    let save_effects = actor.handle(DaemonEvent::SaveLastRequested {
        duration_ms: 30_000,
        request_key: "hotkey-save-last-1".to_string(),
    });
    let reserve = save_effects
        .iter()
        .find_map(|e| match e {
            ActorEffect::ReserveSaveLast {
                t_click_100ns,
                in_ms,
                out_ms,
                request_key,
                session_paused,
                ..
            } => Some((*t_click_100ns, *in_ms, *out_ms, request_key.clone(), *session_paused)),
            _ => None,
        })
        .expect("ReserveSaveLast effect");
    assert_eq!(reserve.0, 7_500 * (HNS_PER_SECOND / 1_000));
    assert_eq!(reserve.1, 0);
    assert_eq!(reserve.2, 7_500);
    assert_eq!(reserve.3, "hotkey-save-last-1");
    assert!(!reserve.4);

    // 2) Constrói segmento 1 pronto ([0, 5_000)) + segmento ativo aberto em memória ([5_000, 7_500))
    //    SEM keyframe IDR de encerramento (cauda de 2,5 s!).
    let mut fx = setup_session_fixture("save-last-tail");
    let (sps, pps) = default_synthetic_h264_sps_pps();
    let mut video_asm = VideoFragmentAssembler::new(VideoAssemblerConfig::new(1920, 1080, 60));
    let mut audio_seg = AudioFragmentSegmenter::new();

    // Empurra 7,5 s de áudio AAC (4 trilhas) em 48 kHz.
    let total_aac_frames = ((7_500u64 * 48).div_ceil(1024)) as usize;
    let mut aac_batch: [Vec<EncodedAacPacket>; 4] = Default::default();
    for i in 0..total_aac_frames {
        let pts_48k = (i as u64) * 1024;
        for (idx, &tid) in AUDIO_TRACK_IDS.iter().enumerate() {
            aac_batch[idx].push(EncodedAacPacket {
                track_id: tid,
                run_no: 1,
                pts_48k,
                duration_48k: 1024,
                priming_trim_samples: if i == 0 { 1024 } else { 0 },
                trailing_trim_samples: 0,
                raw_aac: make_aac_payload(tid, i as u32),
            });
        }
    }
    audio_seg
        .push_encoded_batch(aac_batch)
        .expect("push audio batch");

    // Empurra 450 quadros de vídeo (7,5 s a 60 fps): segmento 1 fecha no quadro 300 (t = 5 s),
    // e quadros 300..450 ficam ABERTOS em memória (sem IDR em 7,5 s!).
    let mut published_seg1_id = None;
    for f in 0..450u32 {
        let pts_90k = u64::from(f) * 1500;
        let utc_ms = fx.base_utc_ms + (u64::from(f) * 1000 / 60) as i64;
        let annex_b = if f % 60 == 0 {
            make_annex_b_idr_with_sps_pps(&sps, &pps, f)
        } else {
            make_annex_b_p_frame(f)
        };
        if let Some(sealed) = video_asm
            .push_annex_b_packet(&annex_b, pts_90k, utc_ms)
            .expect("push video frame")
        {
            let published = publish_sealed_five_track_segment(
                &fx.writer,
                &mut fx.index,
                &fx.managed_root,
                fx.session_id,
                &sealed,
                &mut audio_seg,
                false,
                SOURCE_MASK_MAX,
                fx.config_hash_bytes,
                Vec::new(),
                Vec::new(),
            )
            .expect("publish seg 1");
            published_seg1_id = Some(published.segment_id);
        }
    }
    let seg1_id = published_seg1_id.expect("segment 1 sealed at 5 s");

    // 3) Verifica limite estrito de 32 MiB no snapshot temporário de cauda.
    let huge_payload = vec![0x55u8; (MAX_TAIL_SNAPSHOT_BYTES as usize) + 4096];
    let oversized_err = fx
        .writer
        .write_save_last_tail_snapshot(
            &fx.managed_root,
            &SaveLastTailSnapshotRequest {
                export_id: 999,
                session_id: fx.session_id,
                seq: 2,
                run_no: 1,
                break_reason: BreakReason::Initial,
                start_ms: 5_000,
                end_ms: 7_500,
                start_utc_ms: fx.base_utc_ms + 5_000,
                end_utc_ms: fx.base_utc_ms + 7_500,
                source_mask: SOURCE_MASK_MAX,
                audio_trims: AudioTrimMap::default(),
                config_hash_sha256: fx.config_hash_bytes,
                tracks: vec![TrackFragmentData {
                    track_id: TRACK_ID_VIDEO,
                    base_media_decode_time: 5_000 * 90,
                    samples: vec![FragmentSample {
                        duration: 1500,
                        flags: SAMPLE_FLAG_SYNC_IDR,
                        data: huge_payload,
                    }],
                }],
            },
        )
        .expect_err("snapshot > 32 MiB deve falhar");
    assert!(matches!(
        oversized_err,
        StoreError::FragmentTooLarge { max, .. } if max == MAX_TAIL_SNAPSHOT_BYTES
    ));

    let out_dir = unique_test_dir("save-last-out");

    // 4) Crash com `awaiting_tail` SEM snapshot de cauda -> recovery falha explicitamente (nunca trunca).
    let incomplete_job = fx
        .index
        .create_save_last_export(&CreateSaveLastParams {
            request_key: "req-save-last-crash-incomplete".to_string(),
            session_id: fx.session_id,
            game_name: "VALORANT".to_string(),
            in_ms: 0,
            out_ms: 7_500,
            mode: ExportMode::Mixed,
            local_path: out_dir
                .join("incomplete_crash.mp4")
                .to_string_lossy()
                .to_string(),
            created_utc_ms: fx.base_utc_ms + 7_500,
            ready_segment_ids: vec![seg1_id],
            tail_snapshot_path: None,
        })
        .expect("create incomplete save_last");

    let rec_report_1 = recover_store(
        &fx.db_path,
        &fx.managed_root,
        &RecoveryOptions::new(fx.base_utc_ms + 8_000)
            .with_max_fragment_bytes(MAX_TAIL_SNAPSHOT_BYTES)
            .with_export_root(out_dir.clone()),
    )
    .expect("recover incomplete awaiting_tail");
    assert_eq!(rec_report_1.awaiting_tail_failed, 1);
    let incomplete_after = fx
        .index
        .get_export(incomplete_job.export_id)
        .unwrap()
        .unwrap();
    assert_eq!(incomplete_after.state, ExportDbState::Failed);
    assert!(fx.index.list_active_pins().unwrap().is_empty());

    // 5) Crash DEPOIS de gravar e persistir `tail_snapshot_path` ainda em `awaiting_tail` ->
    //    recovery valida o snapshot e promove `awaiting_tail -> queued` preservando a cauda!
    let crash_recoverable_job = fx
        .index
        .create_save_last_export(&CreateSaveLastParams {
            request_key: "req-save-last-crash-recoverable".to_string(),
            session_id: fx.session_id,
            game_name: "VALORANT".to_string(),
            in_ms: 0,
            out_ms: 7_500,
            mode: ExportMode::Mixed,
            local_path: out_dir
                .join("recovered_tail.mp4")
                .to_string_lossy()
                .to_string(),
            created_utc_ms: fx.base_utc_ms + 7_500,
            ready_segment_ids: vec![seg1_id],
            tail_snapshot_path: None,
        })
        .expect("create recoverable save_last");

    let sealed_tail = video_asm
        .snapshot_open_prefix_for_save_last(Some(7_500 * 90), fx.base_utc_ms + 7_500)
        .expect("snapshot video tail")
        .expect("open tail present");
    let (tail_audio, tail_trims) = audio_seg.snapshot_tracks_for_video_segment(&sealed_tail);
    let mut tail_tracks = vec![sealed_tail.video_track.clone()];
    tail_tracks.extend(tail_audio);

    let written_tail = fx
        .writer
        .write_save_last_tail_snapshot(
            &fx.managed_root,
            &SaveLastTailSnapshotRequest {
                export_id: crash_recoverable_job.export_id,
                session_id: fx.session_id,
                seq: sealed_tail.seq,
                run_no: sealed_tail.run_no,
                break_reason: sealed_tail.break_reason,
                start_ms: sealed_tail.start_ms,
                end_ms: sealed_tail.end_ms,
                start_utc_ms: sealed_tail.start_utc_ms,
                end_utc_ms: sealed_tail.end_utc_ms,
                source_mask: SOURCE_MASK_MAX,
                audio_trims: tail_trims,
                config_hash_sha256: fx.config_hash_bytes,
                tracks: tail_tracks,
            },
        )
        .expect("write verified tail snapshot");
    fx.index
        .set_export_tail_snapshot(
            crash_recoverable_job.export_id,
            &written_tail.rel_path,
            fx.base_utc_ms + 7_510,
        )
        .expect("persist tail_snapshot_path in awaiting_tail");

    let rec_report_2 = recover_store(
        &fx.db_path,
        &fx.managed_root,
        &RecoveryOptions::new(fx.base_utc_ms + 8_500)
            .with_max_fragment_bytes(MAX_TAIL_SNAPSHOT_BYTES)
            .with_export_root(out_dir.clone()),
    )
    .expect("recover valid awaiting_tail");
    assert_eq!(rec_report_2.awaiting_tail_promoted_to_queued, 1);
    let promoted = fx
        .index
        .get_export(crash_recoverable_job.export_id)
        .unwrap()
        .unwrap();
    assert_eq!(promoted.state, ExportDbState::Queued);

    // 6) Fluxo normal completo (`finalize_save_last_with_open_tail` -> `execute_queued_export_job`):
    //    gera clipe completo de 7,5 s (seg 1 + cauda ativa), remove snapshot temporário e libera pins!
    let full_out = out_dir.join("save_last_complete.mp4");
    let normal_job = fx
        .index
        .create_save_last_export(&CreateSaveLastParams {
            request_key: "req-save-last-normal".to_string(),
            session_id: fx.session_id,
            game_name: "VALORANT".to_string(),
            in_ms: 0,
            out_ms: 7_500,
            mode: ExportMode::Mixed,
            local_path: full_out.to_string_lossy().to_string(),
            created_utc_ms: fx.base_utc_ms + 7_500,
            ready_segment_ids: vec![seg1_id],
            tail_snapshot_path: None,
        })
        .expect("create normal save_last");

    let tail_rel = finalize_save_last_with_open_tail(
        &fx.writer,
        &mut fx.index,
        &fx.managed_root,
        normal_job.export_id,
        &video_asm,
        &audio_seg,
        Some(7_500 * 90),
        SOURCE_MASK_MAX,
        fx.base_utc_ms + 7_550,
    )
    .expect("finalize save_last tail")
    .expect("tail snapshot rel path");
    let tail_abs = fx.managed_root.resolve_safe_rel_path(&tail_rel).unwrap();
    assert!(tail_abs.exists());

    let report = execute_queued_export_job(
        &mut fx.index,
        &fx.managed_root,
        normal_job.export_id,
        MultiRunStrategy::CompactWithElst,
        None,
        fx.base_utc_ms + 7_600,
    )
    .expect("execute save_last remux");
    assert_eq!(report.encoder_calls, 0);
    assert_eq!(report.actual_in_ms, 0);
    assert_eq!(report.actual_out_ms, 7_500);

    let mp4_info = inspect_exported_mp4(&full_out).expect("inspect save_last mp4");
    assert!(!mp4_info.has_uuid_box);
    assert!(mp4_info.moov_before_mdat);
    assert_eq!(mp4_info.tracks[0].sample_count, 450); // 300 do seg 1 + 150 da cauda ativa!
    assert!(!tail_abs.exists(), "snapshot temporário deve ser removido após local_ready");

    let outcome = fx
        .index
        .get_export_outcome(normal_job.export_id)
        .unwrap()
        .unwrap();
    assert_eq!(outcome.export.state, ExportDbState::LocalReady);
    assert_eq!(outcome.actual_in_ms, Some(0));
    assert_eq!(outcome.actual_out_ms, Some(7_500));
    assert!(outcome.local_size_bytes.unwrap_or(0) > 0);
    assert!(outcome.local_checksum.as_deref().unwrap_or("").len() == 64);

    // Conclui também o job recuperado do crash e valida zero pins remanescentes.
    let _ = execute_queued_export_job(
        &mut fx.index,
        &fx.managed_root,
        crash_recoverable_job.export_id,
        MultiRunStrategy::CompactWithElst,
        None,
        fx.base_utc_ms + 8_600,
    )
    .expect("execute recovered save_last");
    assert!(fx.index.list_active_pins().unwrap().is_empty());
}

#[test]
fn ipc_plan_confirm_release_monotonic_ttl_and_fifo_pin_concurrency() {
    let mut fx = setup_session_fixture("ipc-ttl-fifo");
    let mut seg_ids = Vec::new();
    for seq in 1..=3u32 {
        let start_ms = u64::from(seq - 1) * 5_000;
        let (sid, _) = publish_synthetic_segment(
            &mut fx,
            seq,
            1,
            BreakReason::Initial,
            start_ms,
            5_000,
            60,
            AudioTrimMap::default(),
        );
        seg_ids.push(sid);
    }

    let clock = Arc::new(FakeClock::new_10mhz(fx.base_utc_ms + 20_000));
    let allow_exit = Arc::new(AtomicBool::new(false));
    let router = IpcRouter::new(
        "tok-b8",
        Some(fx.index),
        Arc::clone(&clock) as Arc<dyn Clock>,
        allow_exit,
    )
    .with_managed_root(fx.managed_root.clone());

    let mut sess = IpcSessionState::new(7777);
    let _ = router.handle_envelope(
        IpcEnvelope {
            id: 1,
            command: IpcCommand::Hello {
                protocol_version: izanagi::PROTOCOL_VERSION,
                auth_token: "tok-b8".to_string(),
            },
        },
        &mut sess,
    );

    let out_dir = unique_test_dir("ipc-ttl-fifo-out");
    let clip_path = out_dir.join("reusable_clip.mp4").to_string_lossy().to_string();

    // 1) PlanExport -> ReleasePlan: DELETE remove a linha `planning`, libera pins e desbloqueia UNIQUE(local_path).
    let plan1 = router.handle_envelope(
        IpcEnvelope {
            id: 2,
            command: IpcCommand::PlanExport {
                session_id: fx.session_id,
                game_name: "VALORANT".to_string(),
                in_ms: 0,
                out_ms: 10_000,
                mode: ExportMode::Mixed,
                local_path: clip_path.clone(),
                strategy: MultiRunStrategy::CompactWithElst,
                request_key: None,
                ttl_ms: Some(60_000),
            },
        },
        &mut sess,
    );
    let plan1_id = match plan1.payload {
        IpcResponsePayload::ExportPlanned { export_id, .. } => export_id,
        other => panic!("esperava ExportPlanned, recebeu {other:?}"),
    };

    let release = router.handle_envelope(
        IpcEnvelope {
            id: 3,
            command: IpcCommand::ReleasePlan { export_id: plan1_id },
        },
        &mut sess,
    );
    assert!(matches!(
        release.payload,
        IpcResponsePayload::PlanReleased { deleted: true, .. }
    ));

    // A linha foi efetivamente DELETADA (não ficou como cancelled) e pins zerados.
    router
        .with_store(|index, _| {
            assert!(index.get_export(plan1_id).unwrap().is_none());
            assert!(index.list_active_pins().unwrap().is_empty());
        })
        .unwrap();

    // 2) Reutiliza EXATAMENTE o mesmo `local_path` + testa TTL monotônico imune a salto manual de UTC!
    let plan2 = router.handle_envelope(
        IpcEnvelope {
            id: 4,
            command: IpcCommand::PlanExport {
                session_id: fx.session_id,
                game_name: "VALORANT".to_string(),
                in_ms: 0,
                out_ms: 10_000,
                mode: ExportMode::Mixed,
                local_path: clip_path.clone(),
                strategy: MultiRunStrategy::CompactWithElst,
                request_key: None,
                ttl_ms: Some(60_000),
            },
        },
        &mut sess,
    );
    let (export_id_2, plan_uuid_2, req_key_2) = match plan2.payload {
        IpcResponsePayload::ExportPlanned {
            export_id,
            plan_id,
            request_key,
            ..
        } => (export_id, plan_id, request_key),
        other => panic!("esperava ExportPlanned reutilizando local_path, recebeu {other:?}"),
    };

    // Salto manual do relógio UTC (+10 minutos), mas o relógio monotônico só avançou 10 s!
    clock.jump_utc_ms(600_000);
    clock.advance_ms(10_000);

    // O plano continua vivo pelo relógio monotônico e confirma normalmente.
    let confirm = router.handle_envelope(
        IpcEnvelope {
            id: 5,
            command: IpcCommand::ConfirmExportPlan {
                plan_id: plan_uuid_2,
                request_key: req_key_2,
                upload: false,
            },
        },
        &mut sess,
    );
    assert!(matches!(
        confirm.payload,
        IpcResponsePayload::ExportPlanConfirmed { export_id, .. } if export_id == export_id_2
    ));

    // 3) Concorrência com retenção FIFO: sob pressão extrema de disco, segmentos pinados (1 e 2)
    //    NÃO são apagados, enquanto o segmento 3 (sem pin) é removido.
    let space = Arc::new(FakeVolumeSpaceProvider::new(1024));
    let mut engine = RetentionEngine::new(Arc::clone(&clock) as Arc<dyn Clock>, space);
    let mut retention_cfg = AppConfig::default();
    retention_cfg.max_buffer_bytes = 1;
    retention_cfg.min_free_reserve_bytes = 10_000_000;
    router
        .with_store(|index, _| {
            let maint = engine
                .run_maintenance(index, &retention_cfg, &fx.managed_root, 0)
                .expect("fifo maintenance with active pins");
            assert_eq!(maint.segments_evicted_by_space + maint.segments_evicted_by_time, 1);
            // Segmentos 1 e 2 continuam intactos porque estão pinados!
            assert!(index.get_segment(seg_ids[0]).unwrap().is_some());
            assert!(index.get_segment(seg_ids[1]).unwrap().is_some());
            assert!(index.get_segment(seg_ids[2]).unwrap().is_none());
        })
        .unwrap();

    // 4) Executa o remux via IPC -> local_ready libera os pins automaticamente via trigger!
    let exec = router.handle_envelope(
        IpcEnvelope {
            id: 6,
            command: IpcCommand::ExecuteExport {
                export_id: export_id_2,
                strategy: MultiRunStrategy::CompactWithElst,
            },
        },
        &mut sess,
    );
    assert!(matches!(
        exec.payload,
        IpcResponsePayload::ExportCompleted {
            export_id,
            encoder_calls: 0,
            actual_in_ms: 0,
            actual_out_ms: 10_000,
            ..
        } if export_id == export_id_2
    ));
    assert!(Path::new(&clip_path).exists());

    // Pins zerados e FIFO agora pode evictar segmentos 1 e 2 normalmente.
    router
        .with_store(|index, _| {
            assert!(index.list_active_pins().unwrap().is_empty());
            let maint2 = engine
                .run_maintenance(index, &retention_cfg, &fx.managed_root, 0)
                .expect("fifo maintenance after pin release");
            assert_eq!(
                maint2.segments_evicted_by_space + maint2.segments_evicted_by_time,
                2
            );
        })
        .unwrap();

    // 5) Testa expiração real pelo relógio monotônico (+61 s) -> DELETE automático.
    router
        .with_store(|index, _| {
            let tracks = build_five_track_segment_tracks(15_000, 5_000, 60, 4);
            let _ = fx
                .writer
                .write_and_publish_fragment(
                    index,
                    &fx.managed_root,
                    &PublishFragmentRequest {
                        session_id: fx.session_id,
                        seq: 4,
                        run_no: 1,
                        break_reason: BreakReason::Initial,
                        start_ms: 15_000,
                        end_ms: 20_000,
                        start_utc_ms: fx.base_utc_ms + 15_000,
                        end_utc_ms: fx.base_utc_ms + 20_000,
                        source_mask: SOURCE_MASK_MAX,
                        audio_trims: AudioTrimMap::default(),
                        config_hash_sha256: fx.config_hash_bytes,
                        tracks,
                        thumbnails: Vec::new(),
                        awaiting_tail_export_ids: Vec::new(),
                    },
                )
                .expect("publish seg 4");
        })
        .unwrap();

    let plan3 = router.handle_envelope(
        IpcEnvelope {
            id: 7,
            command: IpcCommand::PlanExport {
                session_id: fx.session_id,
                game_name: "VALORANT".to_string(),
                in_ms: 15_000,
                out_ms: 20_000,
                mode: ExportMode::Mixed,
                local_path: out_dir.join("expiring.mp4").to_string_lossy().to_string(),
                strategy: MultiRunStrategy::CompactWithElst,
                request_key: None,
                ttl_ms: Some(60_000),
            },
        },
        &mut sess,
    );
    let (exp3_id, exp3_plan_id, exp3_key) = match plan3.payload {
        IpcResponsePayload::ExportPlanned {
            export_id,
            plan_id,
            request_key,
            ..
        } => (export_id, plan_id, request_key),
        other => panic!("esperava ExportPlanned 3, recebeu {other:?}"),
    };

    // Avança 61 s monotônicos -> plano expira e é DELETADO.
    clock.advance_ms(61_000);
    let confirm_expired = router.handle_envelope(
        IpcEnvelope {
            id: 8,
            command: IpcCommand::ConfirmExportPlan {
                plan_id: exp3_plan_id,
                request_key: exp3_key,
                upload: false,
            },
        },
        &mut sess,
    );
    assert_eq!(confirm_expired.error_code(), Some(IpcErrorCode::Expired));
    router
        .with_store(|index, _| {
            assert!(index.get_export(exp3_id).unwrap().is_none());
            assert!(index.list_active_pins().unwrap().is_empty());
        })
        .unwrap();
}
