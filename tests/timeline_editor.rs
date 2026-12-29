use izanagi::daemon::actor::BreakReason;
use izanagi::daemon::clock::FakeClock;
use izanagi::ipc::{
    IpcCommand, IpcEnvelope, IpcResponsePayload, IpcRouter, IpcSessionState,
};
use izanagi::media::{
    avcc_sample_to_annex_b, build_init_segment, extract_avcc_from_init_mp4, hex_to_32_bytes,
    nv12_to_rgba_scaled, pts_90k_to_48k, AudioTrimMap, FragmentSample, InitSegmentConfig,
    MultiRunStrategy, PreviewPlaybackClock, TrackFragmentData, SAMPLE_FLAG_NON_SYNC,
    SAMPLE_FLAG_SYNC_IDR, SOURCE_MASK_MAX, TRACK_ID_DISCORD_AUDIO, TRACK_ID_GAME_AUDIO,
    TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use izanagi::store::{
    ExportMode, ManagedBufferRoot, NewSessionParams, PublishFragmentRequest, SegmentWriter,
    StoreIndex,
};
use izanagi::ui::{
    apply_trim_in_drag, apply_trim_out_drag, apply_trim_range_shift, format_bytes_pt_br,
    format_duration_compact, format_timeline_clock, format_trim_summary, RouterExportDispatcher,
    SelectionExportController, TimelineVisualMap, UiLifecycleState, MIN_TRIM_DURATION_MS,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_test_dir(label: &str) -> PathBuf {
    let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "izanagi-tl-editor-{label}-{}-{n}",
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

fn make_aac_payload(track_id: u32, frame_idx: u32) -> Vec<u8> {
    let mut out = vec![0x21u8, track_id as u8];
    out.extend_from_slice(&frame_idx.to_be_bytes());
    for i in 0..18u8 {
        out.push(((track_id as u8).wrapping_mul(31)) ^ (frame_idx as u8) ^ i);
    }
    out
}

fn build_five_track_segment_tracks(
    start_ms: u64,
    duration_ms: u64,
    idr_interval_frames: usize,
    seed: u32,
) -> Vec<TrackFragmentData> {
    let base_video_90k = start_ms * 90;
    let frame_dur_90k: u32 = 1500;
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

// ============================================================================
// 1. Clamping e conversão das alças arrastáveis In/Out e deslocamento do corte
// ============================================================================

#[test]
fn trim_handles_clamp_within_session_bounds_and_enforce_in_lt_out() {
    let min_ms = 5_000;
    let max_ms = 65_000;

    // Alça esquerda (In) nunca ultrapassa min_ms nem cruza Out - MIN_TRIM_DURATION_MS.
    assert_eq!(apply_trim_in_drag(0, 30_000, min_ms, max_ms), (5_000, 30_000));
    assert_eq!(
        apply_trim_in_drag(40_000, 30_000, min_ms, max_ms),
        (30_000 - MIN_TRIM_DURATION_MS, 30_000)
    );
    assert_eq!(
        apply_trim_in_drag(12_000, 30_000, min_ms, max_ms),
        (12_000, 30_000)
    );

    // Alça direita (Out) nunca cai abaixo de In + MIN_TRIM_DURATION_MS nem passa de max_ms.
    assert_eq!(
        apply_trim_out_drag(20_000, 999_999, min_ms, max_ms),
        (20_000, 65_000)
    );
    assert_eq!(
        apply_trim_out_drag(20_000, 10_000, min_ms, max_ms),
        (20_000, 20_000 + MIN_TRIM_DURATION_MS)
    );
    assert_eq!(
        apply_trim_out_drag(20_000, 45_000, min_ms, max_ms),
        (20_000, 45_000)
    );

    // Deslocamento do intervalo inteiro preserva exatamente a duração e respeita [min_ms, max_ms].
    assert_eq!(
        apply_trim_range_shift(10_000, 15_000, 30_000, min_ms, max_ms),
        (25_000, 40_000)
    );
    assert_eq!(
        apply_trim_range_shift(100_000, 15_000, 30_000, min_ms, max_ms),
        (50_000, 65_000)
    );
    assert_eq!(
        apply_trim_range_shift(-100_000, 15_000, 30_000, min_ms, max_ms),
        (5_000, 20_000)
    );

    // Sessão muito curta (< MIN_TRIM_DURATION_MS): continua mantendo In < Out dentro dos limites.
    let (short_in, short_out) = apply_trim_in_drag(100, 300, 100, 300);
    assert!(short_in < short_out);
    assert!(short_in >= 100 && short_out <= 300);
}

// ============================================================================
// 2. Formatação legível de tempo e resumo automático do corte com pré-roll IDR
// ============================================================================

#[test]
fn timeline_clock_and_trim_summary_format_human_readable_strings() {
    assert_eq!(format_timeline_clock(0, false), "00:00");
    assert_eq!(format_timeline_clock(10_288, true), "00:10.2");
    assert_eq!(format_timeline_clock(111_000, false), "01:51");
    assert_eq!(format_timeline_clock(3_725_400, false), "01:02:05");
    assert_eq!(format_timeline_clock(3_725_400, true), "01:02:05.4");

    assert_eq!(format_duration_compact(30_000), "30s");
    assert_eq!(format_duration_compact(62_000), "1m02s");
    assert_eq!(format_duration_compact(3_910_000), "1h05m10s");
    assert_eq!(format_bytes_pt_br(62_700_000), "62,7 MB");

    let summary = format_trim_summary(111_000, 173_000, Some(107_700), Some(62_700_000));
    assert_eq!(summary.main_line, "Corte: 01:51 -> 02:53 (1m02s) · ~62,7 MB");
    assert_eq!(
        summary.preroll_note.as_deref(),
        Some("início real -3,3 s para corte sem recodificar")
    );

    // Sem diferença significativa de pré-roll IDR (< 100 ms), omite a nota.
    let exact_summary = format_trim_summary(10_000, 40_000, Some(10_000), None);
    assert_eq!(exact_summary.main_line, "Corte: 00:10 -> 00:40 (30s)");
    assert!(exact_summary.preroll_note.is_none());
}

// ============================================================================
// 3. Layout visual da timeline comprime pausas grandes sem esmagar miniaturas
// ============================================================================

#[test]
fn visual_timeline_map_compresses_large_pauses_so_thumbnails_stay_readable() {
    // Cenário real: 60s gravados no run 1, pausa de 30 minutos (1.800.000 ms), depois 60s no run 2.
    let spans = [
        (1u32, 0u64, 30_000u64),
        (1u32, 30_000u64, 60_000u64),
        (2u32, 1_860_000u64, 1_890_000u64),
        (2u32, 1_890_000u64, 1_920_000u64),
    ];

    let map = TimelineVisualMap::from_spans(&spans);
    assert_eq!(map.runs().len(), 2);
    assert_eq!(map.gaps().len(), 1);
    assert_eq!(map.total_recorded_ms(), 120_000);
    assert_eq!(map.gaps()[0].real_gap_ms, 1_800_000);

    // Os trechos gravados devem ocupar mais de 90% da barra visual (nunca esmagados por um bloco amarelo gigante!).
    let recorded_ratio = map.total_recorded_ms() as f64 / map.total_visual_ms() as f64;
    assert!(
        recorded_ratio > 0.90,
        "trechos gravados deveriam dominar a largura visual, mas ficaram em {:.1}%",
        recorded_ratio * 100.0
    );

    // Conversão bidirecional exata dentro de ambos os runs gravados.
    for &t in &[0u64, 15_000, 59_500, 1_860_000, 1_895_000, 1_920_000] {
        let vis = map.media_to_visual_ms(t);
        let roundtrip = map.visual_to_media_ms(vis);
        assert_eq!(roundtrip, t, "roundtrip media <-> visual falhou para {t} ms");
    }
}

// ============================================================================
// 4. Cancelamento/substituição automática de plano `planning` ao mudar seleção
// ============================================================================

#[test]
fn changing_selection_automatically_cancels_previous_planning_row_without_orphans() {
    let base_utc_ms = 1_750_000_000_000i64;
    let root_dir = unique_test_dir("auto-plan-replace");
    let db_path = root_dir.join("index.sqlite3");
    let managed_root =
        ManagedBufferRoot::initialize(&root_dir, Some("tl-editor-uuid")).expect("init buffer");
    let mut index = StoreIndex::open(&db_path).expect("open index");
    let writer = SegmentWriter::new();

    let init_cfg = InitSegmentConfig::synthetic(1280, 720);
    let config_hash_hex = init_cfg.compute_config_hash_hex();
    let config_hash_bytes = hex_to_32_bytes(&config_hash_hex).expect("hash bytes");

    let game = index
        .upsert_game("fortunemill.exe", "FortuneMill")
        .expect("upsert game");
    let session = index
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: managed_root.dir_string(),
            init_path: "placeholder/init.mp4".to_string(),
            init_bytes: 0,
            started_utc_ms: base_utc_ms,
            qpc_origin: 0,
            qpc_frequency: 10_000_000,
            width: 1280,
            height: 720,
            config_hash: config_hash_hex,
        })
        .expect("create session");
    writer
        .write_session_init(&mut index, session.session_id, &managed_root, &init_cfg)
        .expect("write init");

    for seq in 1..=3u32 {
        let start_ms = u64::from(seq - 1) * 5_000;
        let end_ms = start_ms + 5_000;
        let tracks = build_five_track_segment_tracks(start_ms, 5_000, 60, seq);
        writer
            .write_and_publish_fragment(
                &mut index,
                &managed_root,
                &PublishFragmentRequest {
                    session_id: session.session_id,
                    seq,
                    run_no: 1,
                    break_reason: BreakReason::Initial,
                    start_ms,
                    end_ms,
                    start_utc_ms: base_utc_ms + start_ms as i64,
                    end_utc_ms: base_utc_ms + end_ms as i64,
                    source_mask: SOURCE_MASK_MAX,
                    audio_trims: AudioTrimMap::default(),
                    config_hash_sha256: config_hash_bytes,
                    tracks,
                    thumbnails: Vec::new(),
                    awaiting_tail_export_ids: Vec::new(),
                },
            )
            .expect("publish segment");
    }

    let clock = Arc::new(FakeClock::new_10mhz(base_utc_ms + 20_000));
    let router = IpcRouter::new("tl-tok", Some(index), clock, Arc::new(AtomicBool::new(false)))
        .with_managed_root(managed_root);

    // Valida também o novo comando IPC `GetSessionMediaLayout`.
    let mut ipc_session = IpcSessionState::new(777);
    let _ = router.handle_envelope(
        IpcEnvelope {
            id: 1,
            command: IpcCommand::Hello {
                protocol_version: izanagi::PROTOCOL_VERSION,
                auth_token: "tl-tok".to_string(),
            },
        },
        &mut ipc_session,
    );
    let layout_resp = router.handle_envelope(
        IpcEnvelope {
            id: 2,
            command: IpcCommand::GetSessionMediaLayout {
                session_id: session.session_id,
            },
        },
        &mut ipc_session,
    );
    match layout_resp.payload {
        IpcResponsePayload::SessionMediaLayout {
            session_id,
            init_abs_path,
            width,
            height,
            segments,
        } => {
            assert_eq!(session_id, session.session_id);
            assert_eq!((width, height), (1280, 720));
            assert!(PathBuf::from(&init_abs_path).exists());
            assert_eq!(segments.len(), 3);
            assert!(segments.iter().all(|s| PathBuf::from(&s.abs_path).exists()));
        }
        other => panic!("esperava SessionMediaLayout, recebeu {other:?}"),
    }

    let mut dispatcher = RouterExportDispatcher::connect(&router, "tl-tok").expect("dispatcher");
    let mut lifecycle = UiLifecycleState::new();
    let mut ctrl = SelectionExportController::new();

    #[cfg(windows)]
    {
        let out_dir = unique_test_dir("auto-plan-out");

        // 1) Seleção inicial [1_500, 9_000) -> planejamento automático cria exatamente 1 plano `planning`.
        ctrl.update_selection(
            &mut dispatcher,
            &mut lifecycle,
            session.session_id,
            "FortuneMill",
            1_500,
            9_000,
        );
        let plan_a = ctrl
            .plan_current_selection(
                &mut dispatcher,
                &mut lifecycle,
                out_dir.join("clip_a.mp4").to_string_lossy().to_string(),
                ExportMode::Mixed,
                MultiRunStrategy::CompactWithElst,
                None,
                None,
            )
            .expect("plan A");
        assert_eq!(router.status_snapshot().unwrap().active_plan_count, 1);

        // 2) Arraste de alça muda seleção para [3_000, 12_000) -> cancela plano A imediatamente (0 órfãos).
        let released = ctrl.update_selection(
            &mut dispatcher,
            &mut lifecycle,
            session.session_id,
            "FortuneMill",
            3_000,
            12_000,
        );
        assert_eq!(released, 1);
        assert_eq!(router.status_snapshot().unwrap().active_plan_count, 0);

        // 3) Novo planejamento automático substitui sem deixar órfãos (sempre <= 1 `planning`).
        let plan_b = ctrl
            .plan_current_selection(
                &mut dispatcher,
                &mut lifecycle,
                out_dir.join("clip_b.mp4").to_string_lossy().to_string(),
                ExportMode::Editing,
                MultiRunStrategy::CompactWithElst,
                None,
                None,
            )
            .expect("plan B");
        assert_ne!(plan_a.export_id, plan_b.export_id);
        assert_eq!(router.status_snapshot().unwrap().active_plan_count, 1);

        // 4) Sair da aba cancela plano ativo -> 0 `planning` no daemon.
        let released_on_leave = ctrl.cancel_active_plan(&mut dispatcher, &mut lifecycle);
        assert_eq!(released_on_leave, 1);
        assert_eq!(router.status_snapshot().unwrap().active_plan_count, 0);
        let _ = fs::remove_dir_all(&out_dir);
    }

    // Em hosts não-Windows, ainda garantimos que `update_selection` limpa estado local sem erro.
    #[cfg(not(windows))]
    {
        let _ = (
            ctrl.update_selection(
                &mut dispatcher,
                &mut lifecycle,
                session.session_id,
                "FortuneMill",
                1_500,
                9_000,
            ),
            ExportMode::Mixed,
            MultiRunStrategy::CompactWithElst,
        );
        assert!(ctrl.has_valid_selection());
    }

    let _ = fs::remove_dir_all(&root_dir);
}

// ============================================================================
// 5. Helpers puros do decoder H.264 de preview (avcC, Annex-B, NV12->RGBA, Clock)
// ============================================================================

#[test]
fn preview_decoder_avcc_annexb_nv12_and_playback_clock_work_deterministically() {
    let init_cfg = InitSegmentConfig::synthetic(1920, 1080);
    let init_bytes = build_init_segment(&init_cfg).expect("build init.mp4");
    let avcc = extract_avcc_from_init_mp4(&init_bytes).expect("extract avcC");
    assert_eq!((avcc.width, avcc.height), (1920, 1080));
    assert_eq!(avcc.length_size, 4);
    assert!(!avcc.sps.is_empty());
    assert!(!avcc.pps.is_empty());

    let idr_avcc = make_avcc_sample(true, 42);
    let annex_b = avcc_sample_to_annex_b(&idr_avcc, avcc.length_size, Some((&avcc.sps, &avcc.pps)));
    assert!(annex_b.starts_with(&[0, 0, 0, 1]));
    assert!(annex_b.len() > avcc.sps.len() + avcc.pps.len() + 16);

    // NV12 sintético 16×16 cinza neutro (Y=128, U=128, V=128) -> RGBA com downscale 8×8.
    let mut nv12 = vec![128u8; 16 * 16 + 16 * 8];
    for px in &mut nv12[..16 * 16] {
        *px = 200;
    }
    let (dw, dh, rgba) = nv12_to_rgba_scaled(&nv12, 16, 16, 16, 16, 16, 8, 8).expect("nv12->rgba");
    assert_eq!((dw, dh), (8, 8));
    assert_eq!(rgba.len(), 8 * 8 * 4);
    assert_eq!(rgba[3], 255);
    assert!(rgba[0] > 180 && rgba[1] > 180 && rgba[2] > 180);

    // Relógio mestre de reprodução (com gancho de áudio preparado).
    let t0 = Instant::now();
    let mut clock = PreviewPlaybackClock::new(1_000, 3_000);
    clock.play(t0);
    assert!(clock.is_playing());
    let (ms_mid, ended_mid) = clock.advance(t0 + Duration::from_millis(500));
    assert_eq!(ms_mid, 1_500);
    assert!(!ended_mid);
    let (ms_end, ended) = clock.advance(t0 + Duration::from_millis(2_500));
    assert_eq!(ms_end, 3_000);
    assert!(ended);
    assert!(!clock.is_playing());
}
