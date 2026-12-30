use izanagi::daemon::actor::BreakReason;
use izanagi::daemon::clock::FakeClock;
use izanagi::daemon::{CaptureDiagnosticAutoClear, DEFAULT_DIAGNOSTIC_CLEAR_AFTER};
use izanagi::ipc::{
    filter_candidate_segments_for_plan, IpcCommand, IpcEnvelope, IpcResponsePayload, IpcRouter,
    IpcSessionState, ThumbnailDescriptor, PLAN_EXPORT_PREROLL_MS,
};
use izanagi::media::{
    avcc_sample_to_annex_b, build_init_segment, compute_preview_target_size,
    extract_avcc_from_init_mp4, hex_to_32_bytes, nv12_to_rgba_scaled, nv12_to_rgba_scaled_into,
    pts_90k_to_48k, select_remux_candidate_sources, AudioTrimMap, FragmentIndexCache,
    FragmentPrivateMetadata, FragmentSample, IndexedFragment, InitSegmentConfig, MultiRunStrategy,
    PreviewFramePacer, PreviewPlaybackClock, RemuxSourceFragment, TrackFragmentData,
    DEFAULT_FRAGMENT_CACHE_MAX_BYTES, DEFAULT_PREVIEW_FRAME_INTERVAL_MS,
    DEFAULT_PREVIEW_MAX_HEIGHT, DEFAULT_PREVIEW_MAX_WIDTH, REMUX_PLAN_PREROLL_MS,
    SAMPLE_FLAG_NON_SYNC, SAMPLE_FLAG_SYNC_IDR, SOURCE_MASK_MAX, TRACK_ID_DISCORD_AUDIO,
    TRACK_ID_GAME_AUDIO, TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use izanagi::store::{
    ExportMode, ManagedBufferRoot, NewSessionParams, PublishFragmentRequest, SegmentDbState,
    SegmentRecord, SegmentWriter, SessionDbState, StoreIndex, TimelineSegmentEntry,
};
use izanagi::ui::{
    apply_trim_in_drag, apply_trim_out_drag, apply_trim_range_shift, compute_trim_handle_hitboxes,
    create_clip_around_playhead, estimate_selection_bytes_local, find_nearest_thumbnail_within,
    format_bytes_pt_br, format_duration_compact, format_timeline_clock, format_trim_summary,
    sample_tile_thumbnail_descriptors, should_show_fullscreen_connecting_overlay,
    zoom_around_anchor_px, RouterExportDispatcher, SelectionExportController, TimelineState,
    TimelineVisualMap, UiLifecycleState, DEFAULT_CLIP_SELECTION_MS, MIN_TRIM_DURATION_MS,
    MIN_TRIM_HANDLE_HIT_PX,
};
use std::collections::BTreeMap;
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

// ============================================================================
// 6. UX estilo Steam: criar clipe (30s), hitboxes sem sobreposição, zoom no cursor, estimativa local
// ============================================================================

#[test]
fn steam_clip_creation_non_overlapping_hitboxes_cursor_zoom_and_local_estimate() {
    // Sessão de 20 minutos (0 .. 1_200_000 ms), playhead em 06:18 (378_000 ms).
    let (in_ms, out_ms) =
        create_clip_around_playhead(378_000, 0, 1_200_000, DEFAULT_CLIP_SELECTION_MS);
    assert_eq!((in_ms, out_ms), (363_000, 393_000));
    assert_eq!(out_ms - in_ms, 30_000);

    // Clamping nas bordas preserva os 30 s completos.
    assert_eq!(
        create_clip_around_playhead(4_000, 0, 1_200_000, DEFAULT_CLIP_SELECTION_MS),
        (0, 30_000)
    );
    assert_eq!(
        create_clip_around_playhead(1_198_000, 0, 1_200_000, DEFAULT_CLIP_SELECTION_MS),
        (1_170_000, 1_200_000)
    );

    // Hitboxes nunca se sobrepõem e sempre mantêm >= 16 px independentes mesmo com corte estreito (4 px).
    let ((in_l, in_r), (out_l, out_r)) =
        compute_trim_handle_hitboxes(200.0_f32, 204.0_f32, MIN_TRIM_HANDLE_HIT_PX);
    assert!((in_r - in_l) >= MIN_TRIM_HANDLE_HIT_PX - 0.01_f32);
    assert!((out_r - out_l) >= MIN_TRIM_HANDLE_HIT_PX - 0.01_f32);
    assert!(in_r <= out_l);

    // Zoom ancorado no cursor mantém o instante visual sob o mouse praticamente fixo.
    let total_vis = 1_200_000u64;
    let viewport_w = 1_000.0_f32;
    let init_zoom = 1_200.0;
    let init_scroll = 0u64;
    let anchor_px = 400.0_f32;
    let anchor_before = init_scroll + (anchor_px as f64 * init_zoom).round() as u64;
    let (new_zoom, new_scroll) =
        zoom_around_anchor_px(init_zoom, init_scroll, total_vis, viewport_w, anchor_px, 0.5);
    assert!(new_zoom < init_zoom);
    let anchor_after = new_scroll + (anchor_px as f64 * new_zoom).round() as u64;
    assert!(anchor_before.abs_diff(anchor_after) <= 1_000);

    // Estimativa local em RAM (sem IPC/SQLite) soma proporcionalmente `size_bytes` dos segmentos.
    let mut entries = Vec::new();
    for seq in 1..=4u32 {
        let start_ms = u64::from(seq - 1) * 5_000;
        let end_ms = start_ms + 5_000;
        entries.push(TimelineSegmentEntry {
            segment: SegmentRecord {
                segment_id: i64::from(seq),
                session_id: 9,
                seq,
                run_no: 1,
                break_reason: "initial".to_string(),
                start_ms,
                end_ms,
                start_utc_ms: 1_750_000_000_000 + start_ms as i64,
                end_utc_ms: 1_750_000_000_000 + end_ms as i64,
                rel_path: format!("s9/seg_{seq:06}.m4s"),
                size_bytes: 10_000_000,
                checksum: None,
                source_mask: SOURCE_MASK_MAX,
                audio_trim_json: None,
                metadata_version: 1,
                state: SegmentDbState::Ready,
            },
            game_id: 1,
            exe_key: "game.exe".to_string(),
            game_display_name: "Game".to_string(),
            game_color_rgb: 0x33AAFF,
            session_state: SessionDbState::Closed,
            width: 1920,
            height: 1080,
        });
    }
    // Seleção [2_500, 12_500) cobre 50% do seg1 + 100% do seg2 + 50% do seg3 = 20_000_000 bytes.
    assert_eq!(
        estimate_selection_bytes_local(&entries, 9, 2_500, 12_500),
        Some(20_000_000)
    );
    assert_eq!(estimate_selection_bytes_local(&entries, 9, 5_000, 5_000), None);

    // Ao abrir a sessão pela primeira vez, `TimelineState::append_page` posiciona o playhead
    // no fim do último segmento selado (`ready`), e não em `00:00`.
    let mut tl = TimelineState::new(1_750_000_020_000);
    tl.append_page(entries, None, false);
    assert_eq!(tl.selected_session_id, Some(9));
    assert_eq!(tl.playhead_ms, 20_000);
}

// ============================================================================
// 7. Preview leve: teto 768x432, pacer 30 fps, ping-pong RGBA sem realocar e LRU <= 24 MiB
// ============================================================================

#[test]
fn preview_pacer_30fps_ping_pong_buffer_reuse_and_fragment_cache_byte_cap() {
    // Downscale 1920x1080 respeita perfil equilibrado 768x432.
    assert_eq!(
        compute_preview_target_size(
            1920,
            1080,
            DEFAULT_PREVIEW_MAX_WIDTH,
            DEFAULT_PREVIEW_MAX_HEIGHT
        ),
        (768, 432)
    );

    // Pacer 30 fps (33 ms) limita frequência e pula conversão de quadros atrasados (> 45 ms).
    let mut pacer = PreviewFramePacer::new(DEFAULT_PREVIEW_FRAME_INTERVAL_MS, 45);
    assert!(pacer.should_convert_frame(1_000, 1_000));
    pacer.mark_emitted(1_000);
    assert!(!pacer.should_convert_frame(1_016, 1_016)); // 60 fps intermediário descartado
    assert!(pacer.should_convert_frame(1_033, 1_033)); // próximo passo de 30 fps aceito
    assert!(!pacer.should_convert_frame(1_050, 1_200)); // atrasado 150 ms > 45 ms -> pula conversão

    // Ping-pong RGBA: `nv12_to_rgba_scaled_into` reutiliza a mesma alocação sem realocar por quadro.
    let nv12 = vec![128u8; 32 * 32 + 32 * 16];
    let mut buf = Vec::new();
    let (w1, h1) = nv12_to_rgba_scaled_into(&nv12, 32, 32, 32, 32, 32, 16, 16, &mut buf)
        .expect("first convert");
    assert_eq!((w1, h1), (16, 16));
    let ptr_after_first = buf.as_ptr();
    let cap_after_first = buf.capacity();
    let (w2, h2) = nv12_to_rgba_scaled_into(&nv12, 32, 32, 32, 32, 32, 16, 16, &mut buf)
        .expect("second convert");
    assert_eq!((w2, h2), (16, 16));
    assert_eq!(buf.as_ptr(), ptr_after_first);
    assert_eq!(buf.capacity(), cap_after_first);

    // Cache LRU de índices `.m4s` aplica teto estrito em bytes (default 24 MiB e teto customizado).
    assert_eq!(DEFAULT_FRAGMENT_CACHE_MAX_BYTES, 24 * 1024 * 1024);
    let mut cache = FragmentIndexCache::new(10_000, 64);
    let make_frag = |seq: u32| IndexedFragment {
        source_index: seq as usize,
        sequence_number: seq,
        metadata: FragmentPrivateMetadata {
            version: 1,
            session_id: 1,
            seq,
            run_no: 1,
            start_ms: u64::from(seq) * 5_000,
            end_ms: u64::from(seq + 1) * 5_000,
            start_utc_ms: 0,
            end_utc_ms: 0,
            break_reason: BreakReason::Initial,
            source_mask: SOURCE_MASK_MAX,
            audio_trims: AudioTrimMap::default(),
            config_hash_sha256: [0u8; 32],
            media_boxes_sha256: [0u8; 32],
        },
        tracks: BTreeMap::new(),
    };
    cache.insert_with_estimated_bytes(0, make_frag(0), 4_000);
    cache.insert_with_estimated_bytes(1, make_frag(1), 4_000);
    assert_eq!(cache.current_bytes(), 8_000);
    // Tocar item 0 torna item 1 o mais antigo (LRU).
    assert!(cache.get(0).is_some());
    cache.insert_with_estimated_bytes(2, make_frag(2), 4_000);
    assert!(cache.current_bytes() <= 10_000);
    assert!(cache.contains(0));
    assert!(!cache.contains(1));
    assert!(cache.contains(2));
}

// ============================================================================
// 8. Resiliência: auto-clear de diagnóstico, UI sem tela branca e filtro IDR >= 20s no PlanExport
// ============================================================================

#[test]
fn diagnostic_auto_clear_ui_disconnect_resilience_and_plan_export_idr_preroll_filter() {
    // 1) Auto-clear de `capture_diagnostic` somente após >= 5 s de captura saudável contínua.
    let mut auto_clear = CaptureDiagnosticAutoClear::new(DEFAULT_DIAGNOSTIC_CLEAR_AFTER);
    let t0 = Instant::now();
    assert!(!auto_clear.observe_healthy_tick(true, true, t0));
    assert!(!auto_clear.observe_healthy_tick(true, true, t0 + Duration::from_secs(4)));
    assert!(auto_clear.observe_healthy_tick(true, true, t0 + Duration::from_secs(5)));
    // Pausa ou novo erro reseta o contador.
    assert!(!auto_clear.observe_healthy_tick(true, true, t0 + Duration::from_secs(6)));
    auto_clear.reset();
    assert!(!auto_clear.observe_healthy_tick(true, true, t0 + Duration::from_secs(9)));

    // 2) Overlay tela cheia "Conectando..." só aparece no boot inicial (sem status em cache).
    assert!(should_show_fullscreen_connecting_overlay(false, false));
    assert!(!should_show_fullscreen_connecting_overlay(false, true));
    assert!(!should_show_fullscreen_connecting_overlay(true, false));
    assert!(!should_show_fullscreen_connecting_overlay(true, true));

    // 3) Filtro de segmentos candidatos para `PlanExport` em sessão longa de 250 segmentos (1250 s):
    //    garante margem segura de pré-roll IDR (>= 20 s antes de `in_ms`) e exclui segmentos distantes.
    assert!(PLAN_EXPORT_PREROLL_MS >= 20_000);
    assert!(REMUX_PLAN_PREROLL_MS >= 20_000);
    let mut all_records = Vec::new();
    let mut all_sources = Vec::new();
    for seq in 1..=250u32 {
        let start_ms = u64::from(seq - 1) * 5_000;
        let end_ms = start_ms + 5_000;
        all_records.push(SegmentRecord {
            segment_id: i64::from(seq),
            session_id: 7,
            seq,
            run_no: 1,
            break_reason: "initial".to_string(),
            start_ms,
            end_ms,
            start_utc_ms: start_ms as i64,
            end_utc_ms: end_ms as i64,
            rel_path: format!("s7/seg_{seq:06}.m4s"),
            size_bytes: 2_000_000,
            checksum: None,
            source_mask: SOURCE_MASK_MAX,
            audio_trim_json: None,
            metadata_version: 1,
            state: SegmentDbState::Ready,
        });
        all_sources.push(RemuxSourceFragment {
            segment_id: Some(i64::from(seq)),
            seq,
            run_no: 1,
            break_reason: BreakReason::Initial,
            start_ms,
            end_ms,
            audio_trims: AudioTrimMap::default(),
            path: PathBuf::from(format!("seg_{seq:06}.m4s")),
            is_tail_snapshot: false,
        });
    }

    // Seleção de 30 s no meio da sessão: [600_000, 630_000].
    let filtered_records = filter_candidate_segments_for_plan(&all_records, 600_000, 630_000);
    assert!(filtered_records.len() <= 14); // 20s preroll (4 seg) + 30s (6 seg) + 5s postroll (1 seg) + seg anterior
    assert!(filtered_records.first().unwrap().start_ms <= 600_000 - PLAN_EXPORT_PREROLL_MS);
    assert!(filtered_records.last().unwrap().end_ms >= 630_000);

    let filtered_sources = select_remux_candidate_sources(&all_sources, 600_000, 630_000);
    assert!(filtered_sources.len() <= 14);
    assert!(filtered_sources.first().unwrap().start_ms <= 600_000 - REMUX_PLAN_PREROLL_MS);
    assert!(filtered_sources.last().unwrap().end_ms >= 630_000);
}

// ============================================================================
// 9. Miniaturas: amostragem uniforme em sessão de 20+ min e guarda de distância máxima
// ============================================================================

#[test]
fn thumbnail_viewport_sampling_and_max_distance_guard_over_20_min_session() {
    // 625 miniaturas ao longo de 20m50s (1 a cada 2 s).
    let descriptors: Vec<ThumbnailDescriptor> = (0..625i64)
        .map(|i| ThumbnailDescriptor {
            thumbnail_id: i + 1,
            segment_id: (i / 2) + 1,
            session_id: 42,
            timestamp_ms: (i as u64) * 2_000,
            width: 160,
            height: 90,
            size_bytes: 4_500,
        })
        .collect();

    // Amostragem de 12 tiles sobre toda a sessão de 20m50s cobre do início ao fim uniformemente,
    // nunca ficando presa nos primeiros 30 segundos.
    let sampled = sample_tile_thumbnail_descriptors(&descriptors, 0, 1_250_000, 12, 60_000);
    assert_eq!(sampled.len(), 12);
    assert!(sampled.first().unwrap().timestamp_ms < 120_000);
    assert!(sampled.last().unwrap().timestamp_ms > 1_100_000);
    // Todos os IDs selecionados são distintos e crescentes no tempo.
    for pair in sampled.windows(2) {
        assert!(pair[0].thumbnail_id < pair[1].thumbnail_id);
        assert!(pair[0].timestamp_ms < pair[1].timestamp_ms);
    }

    // Guarda de distância máxima: se só existirem miniaturas até `00:30`, consultar em `18:00`
    // com teto de 12 s retorna `None` (nunca repete o mesmo quadro de `00:30` por toda a barra).
    let only_first_30s = &descriptors[..16];
    assert!(find_nearest_thumbnail_within(only_first_30s, 1_080_000, 12_000).is_none());
    let near_start = find_nearest_thumbnail_within(only_first_30s, 14_500, 12_000).expect("near");
    assert_eq!(near_start.descriptor.timestamp_ms, 14_000);
}
