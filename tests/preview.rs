use base64::Engine as _;
use izanagi::capture::{
    copy_bgra_rows_with_pitch, plan_gpu_thumbnail_160x90, CropRect, ThumbnailSlotMeta,
    THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH,
};
use izanagi::daemon::actor::BreakReason;
use izanagi::daemon::clock::FakeClock;
use izanagi::ipc::{
    IpcCommand, IpcEnvelope, IpcResponsePayload, IpcRouter, IpcSessionState, PreviewBatchItem,
    ThumbnailDescriptor,
};
use izanagi::media::{
    hex_to_32_bytes, inspect_exported_mp4, pts_90k_to_48k, AudioTrimMap, FragmentSample,
    InitSegmentConfig, MultiRunStrategy, TrackFragmentData, SAMPLE_FLAG_NON_SYNC,
    SAMPLE_FLAG_SYNC_IDR, SOURCE_MASK_MAX, TRACK_ID_DISCORD_AUDIO, TRACK_ID_GAME_AUDIO,
    TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use izanagi::store::{
    generate_synthetic_bgra_frame, persist_thumbnail_and_register, recover_store,
    ExportMode, ManagedBufferRoot, NewSessionParams, PublishFragmentRequest, RecoveryOptions,
    SegmentWriter, SoftwareJpegThumbnailEncoder, StoreIndex, ThumbnailEncodeJob,
    ThumbnailEnqueueOutcome, ThumbnailError, ThumbnailJpegEncoder, ThumbnailPayload,
    ThumbnailStagingPool, ThumbnailWorker, DEFAULT_THUMBNAIL_JPEG_QUALITY,
};
use izanagi::ui::{
    analyze_selection_pauses, find_nearest_thumbnail, AsyncThumbnailDecoder, ExportSplitAction,
    RouterExportDispatcher, SelectionExportController, SplitButtonOutcome, ThumbnailLruCache,
    TimelineState, UiCloseDisposition, UiLifecycleState,
};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_test_dir(label: &str) -> PathBuf {
    let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "izanagi-b9-{label}-{}-{n}",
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

struct B9SessionFixture {
    root_dir: PathBuf,
    db_path: PathBuf,
    managed_root: ManagedBufferRoot,
    index: StoreIndex,
    writer: SegmentWriter,
    session_id: i64,
    config_hash_bytes: [u8; 32],
    base_utc_ms: i64,
}

impl B9SessionFixture {
    fn new(label: &str, exe_key: &str, game_name: &str, base_utc_ms: i64) -> Self {
        let root_dir = unique_test_dir(label);
        let db_path = root_dir.join("index.sqlite3");
        let managed_root =
            ManagedBufferRoot::initialize(&root_dir, Some("b9-test-uuid")).expect("init buffer");
        let mut index = StoreIndex::open(&db_path).expect("open index");
        let writer = SegmentWriter::new();

        let init_cfg = InitSegmentConfig::synthetic(1920, 1080);
        let config_hash_hex = init_cfg.compute_config_hash_hex();
        let config_hash_bytes = hex_to_32_bytes(&config_hash_hex).expect("hash bytes");

        let game = index.upsert_game(exe_key, game_name).expect("upsert game");
        let session = index
            .create_session(&NewSessionParams {
                game_id: game.game_id,
                root_path: managed_root.dir_string(),
                init_path: "placeholder/init.mp4".to_string(),
                init_bytes: 0,
                started_utc_ms: base_utc_ms,
                qpc_origin: 0,
                qpc_frequency: 10_000_000,
                width: 1920,
                height: 1080,
                config_hash: config_hash_hex,
            })
            .expect("create session");

        writer
            .write_session_init(&mut index, session.session_id, &managed_root, &init_cfg)
            .expect("write init");

        Self {
            root_dir,
            db_path,
            managed_root,
            index,
            writer,
            session_id: session.session_id,
            config_hash_bytes,
            base_utc_ms,
        }
    }

    fn publish_segment(
        &mut self,
        seq: u32,
        run_no: u32,
        break_reason: BreakReason,
        start_ms: u64,
        duration_ms: u64,
        thumbnails: Vec<ThumbnailPayload>,
    ) -> i64 {
        let end_ms = start_ms + duration_ms;
        let tracks = build_five_track_segment_tracks(start_ms, duration_ms, 60, seq);
        let pub_seg = self
            .writer
            .write_and_publish_fragment(
                &mut self.index,
                &self.managed_root,
                &PublishFragmentRequest {
                    session_id: self.session_id,
                    seq,
                    run_no,
                    break_reason,
                    start_ms,
                    end_ms,
                    start_utc_ms: self.base_utc_ms + start_ms as i64,
                    end_utc_ms: self.base_utc_ms + end_ms as i64,
                    source_mask: SOURCE_MASK_MAX,
                    audio_trims: AudioTrimMap::default(),
                    config_hash_sha256: self.config_hash_bytes,
                    tracks,
                    thumbnails,
                    awaiting_tail_export_ids: Vec::new(),
                },
            )
            .expect("publish segment");
        pub_seg.segment_id
    }
}

fn make_test_jpeg_160x90(seed: u8) -> Vec<u8> {
    let bgra = generate_synthetic_bgra_frame(THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT, seed);
    SoftwareJpegThumbnailEncoder
        .encode_bgra(&bgra, THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT, DEFAULT_THUMBNAIL_JPEG_QUALITY)
        .expect("encode synthetic 160x90 JPEG")
}

// ============================================================================
// 1. Paginação de janela UTC na timeline via IPC
// ============================================================================

#[test]
fn timeline_utc_window_pagination_and_cursor_ordering() {
    let base_utc_ms = 1_750_000_000_000i64;
    let mut fx = B9SessionFixture::new("timeline-page", "valorant.exe", "VALORANT", base_utc_ms);

    // Publica 5 segmentos (0..25 s) para o jogo 1.
    for seq in 1..=5u32 {
        fx.publish_segment(seq, 1, BreakReason::Initial, u64::from(seq - 1) * 5_000, 5_000, Vec::new());
    }

    // Encerra sessão 1 e cria sessão 2 com outro jogo (30..45 s) para validar cores distintas e paginação entre sessões.
    fx.index
        .update_session_state(
            fx.session_id,
            izanagi::store::SessionDbState::Closed,
            Some(base_utc_ms + 25_000),
            Some("switch"),
        )
        .expect("close session 1");

    let init_cfg = InitSegmentConfig::synthetic(1920, 1080);
    let hash_hex = init_cfg.compute_config_hash_hex();
    let hash_bytes = hex_to_32_bytes(&hash_hex).unwrap();
    let game2 = fx.index.upsert_game("eldenring.exe", "Elden Ring").unwrap();
    let sess2 = fx
        .index
        .create_session(&NewSessionParams {
            game_id: game2.game_id,
            root_path: fx.managed_root.dir_string(),
            init_path: "placeholder2/init.mp4".to_string(),
            init_bytes: 0,
            started_utc_ms: base_utc_ms + 30_000,
            qpc_origin: 300_000_000,
            qpc_frequency: 10_000_000,
            width: 1920,
            height: 1080,
            config_hash: hash_hex,
        })
        .unwrap();
    fx.writer
        .write_session_init(&mut fx.index, sess2.session_id, &fx.managed_root, &init_cfg)
        .unwrap();

    for seq in 1..=3u32 {
        let start_ms = u64::from(seq - 1) * 5_000;
        let tracks = build_five_track_segment_tracks(start_ms, 5_000, 60, 100 + seq);
        fx.writer
            .write_and_publish_fragment(
                &mut fx.index,
                &fx.managed_root,
                &PublishFragmentRequest {
                    session_id: sess2.session_id,
                    seq,
                    run_no: 1,
                    break_reason: BreakReason::Initial,
                    start_ms,
                    end_ms: start_ms + 5_000,
                    start_utc_ms: base_utc_ms + 30_000 + start_ms as i64,
                    end_utc_ms: base_utc_ms + 30_000 + (start_ms + 5_000) as i64,
                    source_mask: SOURCE_MASK_MAX,
                    audio_trims: AudioTrimMap::default(),
                    config_hash_sha256: hash_bytes,
                    tracks,
                    thumbnails: Vec::new(),
                    awaiting_tail_export_ids: Vec::new(),
                },
            )
            .unwrap();
    }

    // Reserva um segmento em `writing` que NÃO pode vazar na consulta paginada.
    let _ = fx
        .index
        .reserve_segment_writing(&izanagi::store::ReserveSegmentParams {
            session_id: sess2.session_id,
            seq: 4,
            run_no: 1,
            break_reason: BreakReason::Initial,
            provisional_start_ms: 15_000,
            provisional_end_ms: 20_000,
            provisional_start_utc_ms: base_utc_ms + 45_000,
            provisional_end_utc_ms: base_utc_ms + 50_000,
            rel_path: format!("s{:06}/000004.m4s", sess2.session_id),
            source_mask: SOURCE_MASK_MAX,
        })
        .unwrap();

    let clock = Arc::new(FakeClock::new_10mhz(base_utc_ms + 50_000));
    let router = IpcRouter::new("b9-secret", Some(fx.index), clock, Arc::new(AtomicBool::new(false)))
        .with_managed_root(fx.managed_root.clone());

    let mut session = IpcSessionState::new(1001);
    let hello = router.handle_envelope(
        IpcEnvelope {
            id: 1,
            command: IpcCommand::Hello {
                protocol_version: izanagi::PROTOCOL_VERSION,
                auth_token: "b9-secret".to_string(),
            },
        },
        &mut session,
    );
    assert!(matches!(hello.payload, IpcResponsePayload::HelloAck { .. }));

    // Janela UTC [base + 4_000, base + 42_000) deve retornar os 8 segmentos ready paginados de 2 em 2.
    let from_utc = base_utc_ms + 4_000;
    let to_utc = base_utc_ms + 42_000;
    let mut timeline = TimelineState::new(base_utc_ms + 50_000);
    let mut cursor = None;
    let mut pages = 0usize;
    let mut req_id = 2u64;

    loop {
        let resp = router.handle_envelope(
            IpcEnvelope {
                id: req_id,
                command: IpcCommand::QueryTimeline {
                    from_utc_ms: from_utc,
                    to_utc_ms: to_utc,
                    cursor,
                    limit: 2,
                },
            },
            &mut session,
        );
        req_id += 1;
        pages += 1;

        match resp.payload {
            IpcResponsePayload::TimelinePage {
                items,
                next_cursor,
                has_more,
            } => {
                assert!(items.len() <= 2, "página não pode ultrapassar limit=2");
                timeline.append_page(items, next_cursor, has_more);
                if !has_more {
                    assert!(next_cursor.is_none());
                    break;
                }
                assert!(next_cursor.is_some());
                cursor = next_cursor;
            }
            other => panic!("esperava TimelinePage, recebeu {other:?}"),
        }
        assert!(pages <= 10, "loop de paginação não deveria exceder 10 páginas");
    }

    assert_eq!(pages, 4, "8 segmentos com limit=2 devem gerar exatamente 4 páginas");
    assert_eq!(timeline.entries.len(), 8);

    // Verifica ordenação monotônica por `(start_utc_ms, segment_id)` e zero duplicatas.
    let mut seen_ids = HashSet::new();
    for pair in timeline.entries.windows(2) {
        let a = &pair[0].segment;
        let b = &pair[1].segment;
        assert!((a.start_utc_ms, a.segment_id) < (b.start_utc_ms, b.segment_id));
    }
    for e in &timeline.entries {
        assert!(seen_ids.insert(e.segment.segment_id));
    }

    // Cores determinísticas distintas para os 2 jogos.
    let sessions = timeline.distinct_sessions();
    assert_eq!(sessions.len(), 2);
    assert_ne!(sessions[0].2, sessions[1].2);

    let _ = fs::remove_dir_all(&fx.root_dir);
}

// ============================================================================
// 2. Evicção estrita do cache LRU de miniaturas + decodificação fora da thread UI
// ============================================================================

struct InstrumentedGpuTexture {
    _id: i64,
    live_counter: Arc<AtomicUsize>,
}

impl InstrumentedGpuTexture {
    fn new(id: i64, live_counter: Arc<AtomicUsize>) -> Self {
        live_counter.fetch_add(1, Ordering::SeqCst);
        Self {
            _id: id,
            live_counter,
        }
    }
}

impl Drop for InstrumentedGpuTexture {
    fn drop(&mut self) {
        self.live_counter.fetch_sub(1, Ordering::SeqCst);
    }
}

#[test]
fn thumbnail_lru_cache_enforces_strict_cap_and_drops_handles_outside_viewport() {
    let live_gpu_textures = Arc::new(AtomicUsize::new(0));
    let mut cache = ThumbnailLruCache::new(4);

    // Insere 10 texturas: em nenhum momento o total vivo na GPU pode ultrapassar o teto de 4.
    for id in 1..=10i64 {
        let evicted = cache.insert(id, InstrumentedGpuTexture::new(id, Arc::clone(&live_gpu_textures)));
        drop(evicted);
        assert!(cache.len() <= 4);
        assert!(
            live_gpu_textures.load(Ordering::SeqCst) <= 4,
            "teto estrito de texturas GPU violado"
        );
    }

    assert_eq!(cache.lru_to_mru_ids(), vec![7, 8, 9, 10]);

    // Acesso ao item 7 promove-o para MRU; ao inserir 11, o despejado deve ser o 8 (não o 7).
    assert!(cache.get(7).is_some());
    assert_eq!(cache.lru_to_mru_ids(), vec![8, 9, 10, 7]);
    let evicted = cache.insert(11, InstrumentedGpuTexture::new(11, Arc::clone(&live_gpu_textures)));
    assert_eq!(evicted.len(), 1);
    assert_eq!(evicted[0].0, 8);
    drop(evicted);
    assert_eq!(live_gpu_textures.load(Ordering::SeqCst), 4);
    assert_eq!(cache.lru_to_mru_ids(), vec![9, 10, 7, 11]);

    // Liberação de texturas fora da viewport/janela ativa (`retain_window`).
    let active_window: HashSet<i64> = [7, 11].into_iter().collect();
    let window_evicted = cache.retain_window(&active_window);
    assert_eq!(window_evicted.len(), 2);
    drop(window_evicted);
    assert_eq!(cache.len(), 2);
    assert_eq!(live_gpu_textures.load(Ordering::SeqCst), 2);

    // Marcação `Gone` despeja imediatamente a textura associada.
    drop(cache.mark_gone(7));
    assert!(cache.is_gone(7));
    assert_eq!(live_gpu_textures.load(Ordering::SeqCst), 1);

    // Clear libera tudo.
    drop(cache.clear());
    assert_eq!(live_gpu_textures.load(Ordering::SeqCst), 0);

    // Valida resolução de Hover Frame Preview (miniatura mais próxima e distância Δ ms).
    let descs = vec![
        ThumbnailDescriptor {
            thumbnail_id: 1,
            segment_id: 10,
            session_id: 1,
            timestamp_ms: 0,
            width: 160,
            height: 90,
            size_bytes: 2048,
        },
        ThumbnailDescriptor {
            thumbnail_id: 2,
            segment_id: 10,
            session_id: 1,
            timestamp_ms: 5_000,
            width: 160,
            height: 90,
            size_bytes: 2048,
        },
    ];
    let nearest = find_nearest_thumbnail(&descs, 4_200).expect("miniatura mais próxima");
    assert_eq!(nearest.descriptor.thumbnail_id, 2);
    assert_eq!(nearest.signed_delta_ms, -800);
    assert_eq!(nearest.abs_delta_ms, 800);
}

#[test]
fn async_thumbnail_decoder_decodes_off_ui_thread_and_cancels_stale_generation() {
    let decoder = AsyncThumbnailDecoder::spawn(16).expect("spawn async decoder");
    let jpeg1 = make_test_jpeg_160x90(11);
    let jpeg2_b64 = base64::engine::general_purpose::STANDARD.encode(make_test_jpeg_160x90(42));

    assert!(decoder.try_submit_jpeg(101, jpeg1));
    assert!(decoder.try_submit_base64(102, &jpeg2_b64));

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut decoded = Vec::new();
    while decoded.len() < 2 && Instant::now() < deadline {
        decoded.extend(decoder.poll_decoded(8));
        if decoded.len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    assert_eq!(decoded.len(), 2, "deve decodificar ambas as miniaturas fora da UI");
    for img in &decoded {
        assert_eq!(img.width, THUMBNAIL_WIDTH);
        assert_eq!(img.height, THUMBNAIL_HEIGHT);
        assert_eq!(img.rgba.len(), (THUMBNAIL_WIDTH * THUMBNAIL_HEIGHT * 4) as usize);
    }

    let gen_before = decoder.current_generation();
    let gen_after = decoder.cancel_stale_requests();
    assert_eq!(gen_after, gen_before + 1);
    decoder.shutdown();
}

// ============================================================================
// 3. Backpressure não-bloqueante na fila de miniaturas + 2 slots STAGING + RowPitch
// ============================================================================

struct GatedSlowEncoder {
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl ThumbnailJpegEncoder for GatedSlowEncoder {
    fn encode_bgra(
        &self,
        bgra: &[u8],
        width: u32,
        height: u32,
        quality: f32,
    ) -> Result<Vec<u8>, ThumbnailError> {
        let (lock, cvar) = &*self.gate;
        let mut open = lock.lock().unwrap();
        while !*open {
            open = cvar.wait(open).unwrap();
        }
        drop(open);
        SoftwareJpegThumbnailEncoder.encode_bgra(bgra, width, height, quality)
    }
}

#[test]
fn thumbnail_queue_backpressure_is_non_blocking_and_two_staging_slots_skip_when_busy() {
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let encoder = Arc::new(GatedSlowEncoder {
        gate: Arc::clone(&gate),
    });

    // Fila limitada a 2 trabalhos pendentes (seção 2.1).
    let worker = ThumbnailWorker::spawn(2, DEFAULT_THUMBNAIL_JPEG_QUALITY, encoder, None)
        .expect("spawn thumbnail worker");

    let bgra = generate_synthetic_bgra_frame(THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT, 7);
    let started = Instant::now();
    let mut enqueued = 0usize;
    let mut dropped = 0usize;

    for i in 0..16u32 {
        let outcome = worker.try_submit(ThumbnailEncodeJob {
            session_id: 1,
            segment_id: Some(1),
            seq: i + 1,
            generation: 1,
            timestamp_ms: u64::from(i) * 5_000,
            width: THUMBNAIL_WIDTH,
            height: THUMBNAIL_HEIGHT,
            bgra_bytes: bgra.clone(),
        });
        match outcome {
            ThumbnailEnqueueOutcome::Enqueued => enqueued += 1,
            ThumbnailEnqueueOutcome::DroppedBackpressure => dropped += 1,
            ThumbnailEnqueueOutcome::WorkerStopped => panic!("worker parou inesperadamente"),
        }
    }

    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "enfileiramento sob backpressure não pode bloquear o produtor (levou {elapsed:?})"
    );
    assert!(enqueued >= 1 && enqueued <= 3, "enfileirados esperados <= cap+1, obtido {enqueued}");
    assert!(dropped >= 13, "excedentes devem ser descartados sob backpressure, obtido {dropped}");

    // Libera o portão para encerrar o worker com limpeza.
    {
        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while worker.metrics().completed < enqueued as u64 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let metrics = worker.metrics();
    assert_eq!(metrics.enqueued, enqueued as u64);
    assert_eq!(metrics.dropped_backpressure, dropped as u64);
    assert_eq!(metrics.completed, enqueued as u64);
    worker.shutdown();

    // Máquina de estados dos 2 slots STAGING (seção 10).
    let mut pool = ThumbnailStagingPool::new();
    let meta = |ts: u64, gen: u64| ThumbnailSlotMeta {
        session_id: 1,
        segment_id: Some(1),
        seq: 1,
        generation: gen,
        timestamp_ms: ts,
    };
    let s0 = pool.try_acquire(meta(0, 1)).expect("slot 0 livre");
    let s1 = pool.try_acquire(meta(5_000, 1)).expect("slot 1 livre");
    assert_ne!(s0, s1);
    assert_eq!(pool.occupied_count(), 2);

    // Ambos ocupados -> pula amostra imediatamente sem bloquear.
    assert!(pool.try_acquire(meta(10_000, 1)).is_none());
    assert_eq!(pool.skipped_busy_count(), 1);

    // DXGI_ERROR_WAS_STILL_DRAWING mantém slot ocupado sem flush.
    pool.record_still_drawing(s0);
    assert_eq!(pool.still_drawing_deferrals(), 1);
    assert_eq!(pool.occupied_count(), 2);

    // Concluir slot 0 libera vaga para próxima amostra.
    let finished = pool.complete_slot(s0).expect("metadados preservados");
    assert_eq!(finished.timestamp_ms, 0);
    assert!(pool.try_acquire(meta(15_000, 2)).is_some());

    // Invalidar geração 1 limpa o slot 1 antigo, preservando geração 2.
    pool.invalidate_generation(2);
    assert_eq!(pool.occupied_count(), 1);

    // Valida cópia de linhas BGRA respeitando RowPitch maior que width*4 (alinhamento DXGI).
    let width = 8u32;
    let height = 4u32;
    let row_bytes = (width * 4) as usize;
    let row_pitch = row_bytes + 64;
    let mut padded = vec![0xEEu8; row_pitch * (height as usize)];
    for row in 0..height as usize {
        for x in 0..row_bytes {
            padded[row * row_pitch + x] = ((row * 31 + x) & 0xFF) as u8;
        }
    }
    let packed = copy_bgra_rows_with_pitch(&padded, row_pitch, width, height).expect("copy pitch");
    assert_eq!(packed.len(), row_bytes * (height as usize));
    for row in 0..height as usize {
        for x in 0..row_bytes {
            assert_eq!(packed[row * row_bytes + x], ((row * 31 + x) & 0xFF) as u8);
        }
    }

    // Valida plano de redução 160×90 na GPU (16:9, ultrawide e 4:3).
    let p169 = plan_gpu_thumbnail_160x90(1920, 1080, 1920, 1080, false).unwrap();
    assert_eq!(p169.dst_rect, CropRect { x: 0, y: 0, width: 160, height: 90 });

    let puw = plan_gpu_thumbnail_160x90(3440, 1440, 3440, 1440, true).unwrap();
    assert_eq!(puw.src_crop, CropRect { x: 440, y: 0, width: 2560, height: 1440 });
    assert_eq!(puw.dst_rect, CropRect { x: 0, y: 0, width: 160, height: 90 });

    let p43 = plan_gpu_thumbnail_160x90(1280, 960, 1280, 960, false).unwrap();
    assert_eq!(p43.dst_rect.height, 90);
    assert_eq!(p43.dst_rect.width, 120);
    assert_eq!(p43.dst_rect.x, 20);
}

// ============================================================================
// 4. Persistência atômica em thumbs/, PreviewBatch/Gone, recovery.rs e FIFO
// ============================================================================

#[test]
fn thumbnail_atomic_persistence_preview_batch_gone_recovery_and_fifo() {
    let base_utc_ms = 1_750_100_000_000i64;
    let mut fx = B9SessionFixture::new("thumb-persist", "cs2.exe", "Counter-Strike 2", base_utc_ms);

    let seg_id = fx.publish_segment(1, 1, BreakReason::Initial, 0, 5_000, Vec::new());

    // Persiste miniatura fora do caminho crítico após o segmento já estar `ready`.
    let jpeg = make_test_jpeg_160x90(99);
    let payload = ThumbnailPayload {
        timestamp_ms: 2_500,
        width: THUMBNAIL_WIDTH,
        height: THUMBNAIL_HEIGHT,
        jpeg_bytes: jpeg.clone(),
    };
    let thumb_rec = persist_thumbnail_and_register(
        &mut fx.index,
        &fx.managed_root,
        fx.session_id,
        seg_id,
        1,
        &payload,
    )
    .expect("persistir e registrar miniatura")
    .expect("segmento está ready");

    assert!(thumb_rec.rel_path.contains("/thumbs/"));
    let thumb_abs = fx.managed_root.resolve_safe_rel_path(&thumb_rec.rel_path).unwrap();
    assert!(thumb_abs.is_file());

    // Cria órfãos em `thumbs/` e executa `recover_store`: a miniatura indexada deve sobreviver e os órfãos sumirem.
    let thumbs_dir = thumb_abs.parent().unwrap();
    let orphan_jpg = thumbs_dir.join("999999-1234.jpg");
    let orphan_part = thumbs_dir.join("999999-1234.jpg.part");
    fs::write(&orphan_jpg, b"orphan").unwrap();
    fs::write(&orphan_part, b"part").unwrap();

    let db_path = fx.db_path.clone();
    let managed_root = fx.managed_root.clone();
    let session_id = fx.session_id;
    let root_dir = fx.root_dir.clone();
    drop(fx.index);

    let rec_report = recover_store(&db_path, &managed_root, &RecoveryOptions::new(base_utc_ms + 10_000))
        .expect("recover_store");
    assert!(rec_report.sqlite_quick_check_ok);
    assert!(thumb_abs.is_file(), "miniatura indexada deve ser preservada pelo recovery");
    assert!(!orphan_jpg.exists(), "JPEG órfão em thumbs/ deve ser removido pelo recovery");
    assert!(!orphan_part.exists(), "arquivo .part em thumbs/ deve ser removido pelo recovery");

    // Reabre índice e testa ListThumbnails + PreviewBatch + transição para Gone sob FIFO (`deleting`).
    let index = StoreIndex::open(&db_path).expect("reopen index");
    let clock = Arc::new(FakeClock::new_10mhz(base_utc_ms + 10_000));
    let router = IpcRouter::new("secret", Some(index), clock, Arc::new(AtomicBool::new(false)))
        .with_managed_root(managed_root.clone());

    let mut ipc_sess = IpcSessionState::new(2002);
    let _ = router.handle_envelope(
        IpcEnvelope {
            id: 1,
            command: IpcCommand::Hello {
                protocol_version: izanagi::PROTOCOL_VERSION,
                auth_token: "secret".to_string(),
            },
        },
        &mut ipc_sess,
    );

    let list_resp = router.handle_envelope(
        IpcEnvelope {
            id: 2,
            command: IpcCommand::ListThumbnails {
                session_id,
                from_ms: 0,
                to_ms: 5_000,
                cursor: None,
                limit: 128,
            },
        },
        &mut ipc_sess,
    );
    let thumb_id = match list_resp.payload {
        IpcResponsePayload::ThumbnailsPage { items, has_more, .. } => {
            assert!(!has_more);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].width, 160);
            assert_eq!(items[0].height, 90);
            items[0].thumbnail_id
        }
        other => panic!("esperava ThumbnailsPage, recebeu {other:?}"),
    };

    let batch_resp = router.handle_envelope(
        IpcEnvelope {
            id: 3,
            command: IpcCommand::PreviewBatch {
                thumbnail_ids: vec![thumb_id, 999_999],
            },
        },
        &mut ipc_sess,
    );
    match batch_resp.payload {
        IpcResponsePayload::PreviewBatch { items, truncated } => {
            assert!(!truncated);
            assert_eq!(items.len(), 2);
            match &items[0] {
                PreviewBatchItem::Ready {
                    thumbnail_id,
                    width,
                    height,
                    jpeg_base64,
                } => {
                    assert_eq!(*thumbnail_id, thumb_id);
                    assert_eq!(*width, 160);
                    assert_eq!(*height, 90);
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(jpeg_base64)
                        .expect("decode base64");
                    assert_eq!(raw, jpeg);
                }
                other => panic!("esperava Ready, recebeu {other:?}"),
            }
            assert_eq!(items[1], PreviewBatchItem::Gone { thumbnail_id: 999_999 });
        }
        other => panic!("esperava PreviewBatch, recebeu {other:?}"),
    }

    // Marca segmento como `deleting` (FIFO): PreviewBatch deve recusar leitura e retornar `Gone`.
    let deleting = router
        .with_store(|store, _| store.select_and_mark_deleting_oldest(&[], None))
        .unwrap()
        .unwrap()
        .expect("selecionar segmento para deleting");
    assert_eq!(deleting.segment_id, seg_id);
    assert_eq!(deleting.thumbnail_rel_paths, vec![thumb_rec.rel_path.clone()]);

    let gone_resp = router.handle_envelope(
        IpcEnvelope {
            id: 4,
            command: IpcCommand::PreviewBatch {
                thumbnail_ids: vec![thumb_id],
            },
        },
        &mut ipc_sess,
    );
    match gone_resp.payload {
        IpcResponsePayload::PreviewBatch { items, .. } => {
            assert_eq!(items, vec![PreviewBatchItem::Gone { thumbnail_id: thumb_id }]);
        }
        other => panic!("esperava PreviewBatch Gone, recebeu {other:?}"),
    }

    let _ = fs::remove_dir_all(&root_dir);
}

// ============================================================================
// 5. Máquina de estados In/Out (snap IDR, pausas compactadas, ReleasePlan, Split Button)
// ============================================================================

#[test]
fn selection_export_state_machine_idr_snap_pauses_release_plan_and_split_button() {
    let base_utc_ms = 1_750_200_000_000i64;
    let mut fx = B9SessionFixture::new("export-sm", "valorant.exe", "VALORANT", base_utc_ms);

    // Run 1: 0..10 s (2 segmentos de 5 s, IDR a cada 1 s = 60 frames).
    fx.publish_segment(1, 1, BreakReason::Initial, 0, 5_000, Vec::new());
    fx.publish_segment(2, 1, BreakReason::Initial, 5_000, 5_000, Vec::new());

    // Pausa deliberada (`Paused(A)` / `BreakReason::Focus`) de 5 s (10..15 s).
    // Run 2: 15..25 s (2 segmentos de 5 s).
    fx.publish_segment(3, 2, BreakReason::Focus, 15_000, 5_000, Vec::new());
    fx.publish_segment(4, 2, BreakReason::Focus, 20_000, 5_000, Vec::new());

    // Valida análise local de pausas na timeline antes mesmo de chamar PlanExport.
    let page = fx
        .index
        .query_timeline_page(base_utc_ms, base_utc_ms + 30_000, None, 100)
        .unwrap();
    let pause_info = analyze_selection_pauses(&page.items, fx.session_id, 2_500, 22_000);
    assert_eq!(pause_info.run_count, 2);
    assert_eq!(pause_info.deliberate_pause_count, 1);
    assert_eq!(pause_info.compacted_pause_ms, 5_000);
    assert!(!pause_info.requires_split_fallback);

    let root_dir = fx.root_dir.clone();
    let session_id = fx.session_id;
    let out_dir = unique_test_dir("b9-export-out");

    let clock = Arc::new(FakeClock::new_10mhz(base_utc_ms + 30_000));
    let router = IpcRouter::new("b9-tok", Some(fx.index), clock, Arc::new(AtomicBool::new(false)))
        .with_managed_root(fx.managed_root.clone());

    let mut dispatcher = RouterExportDispatcher::connect(&router, "b9-tok").expect("auth router");
    let mut lifecycle = UiLifecycleState::new();
    let mut ctrl = SelectionExportController::new();

    // Em Windows, `PlanExport` usa `BCryptGenRandom` para `plan_id`. Em hosts POSIX de desenvolvimento,
    // validamos abaixo tanto o fluxo completo quanto o comportamento determinístico da máquina de estados.
    #[cfg(windows)]
    {
        // A) Seleção cruzando a pausa deliberada [2_500, 22_000):
        //    PlanExport deve ajustar imediatamente o início ao IDR anterior (2_000 ms) e sinalizar pausa compactada!
        ctrl.update_selection(
            &mut dispatcher,
            &mut lifecycle,
            session_id,
            "VALORANT",
            2_500,
            22_000,
        );

        let mixed_path = out_dir.join("clip_mixed_pause.mp4").to_string_lossy().to_string();
        let outcome = ctrl
            .dispatch_split_button(
                &mut dispatcher,
                &mut lifecycle,
                ExportSplitAction::ExportClipMixed,
                mixed_path.clone(),
                Some("req-b9-pause-1".to_string()),
                true,
            )
            .expect("split button em seleção com pausa deve planejar e pedir confirmação");

        let plan = match outcome {
            SplitButtonOutcome::AwaitingMultiRunConfirmation(p) => p,
            other => panic!("esperava AwaitingMultiRunConfirmation, recebeu {other:?}"),
        };
        assert_eq!(plan.actual_in_ms, 2_000, "in_ms=2500 deve dar snap imediato ao IDR em 2000 ms");
        assert_eq!(ctrl.snapped_in_ms, Some(2_000));
        assert_eq!(ctrl.idr_preroll_ms(), 500);
        assert_eq!(plan.run_count, 2);
        assert_eq!(plan.compacted_pause_ms, 5_000);
        assert!(plan.requires_multi_run_confirmation);
        assert!(ctrl.has_compacted_pauses());
        assert_eq!(lifecycle.tracked_plan_ids(), &[plan.export_id]);

        // Sem confirmação explícita da pausa compactada, `confirm_active_plan` deve recusar.
        assert!(ctrl.confirm_active_plan(&mut dispatcher, &mut lifecycle, true).is_err());

        // B) Mudar seleção drena `ReleasePlan` automaticamente (DELETE na tabela `exports` + pins liberados).
        let released = ctrl.update_selection(
            &mut dispatcher,
            &mut lifecycle,
            session_id,
            "VALORANT",
            1_500,
            8_000,
        );
        assert_eq!(released, 1, "alterar seleção deve drenar ReleasePlan do plano anterior");
        assert!(ctrl.active_plan().is_none());
        assert!(lifecycle.tracked_plan_ids().is_empty());
        assert_eq!(router.status_snapshot().unwrap().active_plan_count, 0);

        // C) Split Button — Modo 1: Exportar Clipe (Mixado: 1 vídeo + 1 AAC Mix) em trecho único [1_500, 8_000).
        let mixed_single_path = out_dir.join("clip_mixed.mp4").to_string_lossy().to_string();
        let mixed_done = ctrl
            .dispatch_split_button(
                &mut dispatcher,
                &mut lifecycle,
                ExportSplitAction::ExportClipMixed,
                mixed_single_path.clone(),
                Some("req-b9-mixed-1".to_string()),
                true,
            )
            .expect("exportação mixada");
        match mixed_done {
            SplitButtonOutcome::Completed {
                mode,
                output_paths,
                actual_in_ms,
                encoder_calls,
                ..
            } => {
                assert_eq!(mode, ExportMode::Mixed);
                assert_eq!(actual_in_ms, 1_000);
                assert_eq!(encoder_calls, 0);
                assert_eq!(output_paths.len(), 1);
                let inspected = inspect_exported_mp4(std::path::Path::new(&output_paths[0])).unwrap();
                assert_eq!(inspected.tracks.len(), 2, "Mixado deve ter 1 vídeo + 1 AAC Mix");
            }
            other => panic!("esperava Completed (Mixed), recebeu {other:?}"),
        }

        // D) Split Button — Modo 2: Exportar para Edição (Multifaixa: 1 vídeo + 3 AAC Jogo/Discord/Mic).
        let edit_single_path = out_dir.join("clip_editing.mp4").to_string_lossy().to_string();
        let edit_done = ctrl
            .dispatch_split_button(
                &mut dispatcher,
                &mut lifecycle,
                ExportSplitAction::ExportForEditingMultitrack,
                edit_single_path.clone(),
                Some("req-b9-edit-1".to_string()),
                true,
            )
            .expect("exportação para edição");
        match edit_done {
            SplitButtonOutcome::Completed {
                mode,
                output_paths,
                actual_in_ms,
                encoder_calls,
                ..
            } => {
                assert_eq!(mode, ExportMode::Editing);
                assert_eq!(actual_in_ms, 1_000);
                assert_eq!(encoder_calls, 0);
                assert_eq!(output_paths.len(), 1);
                let inspected = inspect_exported_mp4(std::path::Path::new(&output_paths[0])).unwrap();
                assert_eq!(inspected.tracks.len(), 4, "Edição deve ter 1 vídeo + 3 trilhas AAC");
            }
            other => panic!("esperava Completed (Editing), recebeu {other:?}"),
        }

        // E) Fallback dividido por `run_no` em seleção que cruza pausa [2_500, 22_000).
        ctrl.update_selection(
            &mut dispatcher,
            &mut lifecycle,
            session_id,
            "VALORANT",
            2_500,
            22_000,
        );
        ctrl.set_multi_run_strategy(&mut dispatcher, &mut lifecycle, MultiRunStrategy::SplitByRunNo);
        let split_path = out_dir.join("clip_split.mp4").to_string_lossy().to_string();
        let split_done = ctrl
            .dispatch_split_button(
                &mut dispatcher,
                &mut lifecycle,
                ExportSplitAction::ExportClipMixed,
                split_path,
                Some("req-b9-split-1".to_string()),
                true,
            )
            .expect("fallback SplitByRunNo");
        match split_done {
            SplitButtonOutcome::Completed {
                strategy,
                output_paths,
                encoder_calls,
                ..
            } => {
                assert_eq!(strategy, MultiRunStrategy::SplitByRunNo);
                assert_eq!(encoder_calls, 0);
                assert_eq!(output_paths.len(), 2, "SplitByRunNo deve gerar 2 arquivos (um por run_no)");
            }
            other => panic!("esperava Completed (SplitByRunNo), recebeu {other:?}"),
        }

        // F) Fronteira `Unsupported` no Split Button (Drive) sem quebrar estado da UI.
        if !izanagi::DRIVE_COMPILED {
            let drive_res = ctrl
                .dispatch_split_button(
                    &mut dispatcher,
                    &mut lifecycle,
                    ExportSplitAction::ExportAndUploadDrive,
                    out_dir.join("unused.mp4").to_string_lossy().to_string(),
                    None,
                    true,
                )
                .expect("fronteira Unsupported não deve retornar erro fatal");
            assert!(matches!(
                drive_res,
                SplitButtonOutcome::UnsupportedFeature { ref feature, .. } if feature == "drive"
            ));
        }

        // G) Drenagem garantida de `ReleasePlan` ao fechar janela (`WM_CLOSE` -> bandeja).
        ctrl.set_multi_run_strategy(
            &mut dispatcher,
            &mut lifecycle,
            MultiRunStrategy::CompactWithElst,
        );
        let pending_plan = ctrl
            .plan_current_selection(
                &mut dispatcher,
                &mut lifecycle,
                out_dir.join("pending_close.mp4").to_string_lossy().to_string(),
                ExportMode::Mixed,
                MultiRunStrategy::CompactWithElst,
                Some("req-b9-close-1".to_string()),
                None,
            )
            .expect("criar plano pendente antes de WM_CLOSE");
        assert_eq!(router.status_snapshot().unwrap().active_plan_count, 1);

        let disp = ctrl.on_window_closing(&mut dispatcher, &mut lifecycle);
        assert_eq!(
            disp,
            UiCloseDisposition::CancelCloseAndDrainPlans { released_plans: 1 }
        );
        assert_eq!(lifecycle.complete_ui_only_close(), UiCloseDisposition::CloseUiProcessOnly);
        assert_eq!(router.status_snapshot().unwrap().active_plan_count, 0);
        // Plano `planning` foi removido via DELETE (não polui histórico nem trava `local_path`).
        let found = router
            .with_store(|s, _| s.get_export(pending_plan.export_id))
            .unwrap()
            .unwrap();
        assert!(found.is_none());
    }

    #[cfg(not(windows))]
    {
        // Validação cruzada da fronteira Unsupported e do fechamento limpo fora do Windows.
        ctrl.update_selection(
            &mut dispatcher,
            &mut lifecycle,
            session_id,
            "VALORANT",
            2_500,
            22_000,
        );
        if !izanagi::DRIVE_COMPILED {
            let drive_res = ctrl
                .dispatch_split_button(
                    &mut dispatcher,
                    &mut lifecycle,
                    ExportSplitAction::ExportAndUploadDrive,
                    out_dir.join("unused.mp4").to_string_lossy().to_string(),
                    None,
                    true,
                )
                .expect("fronteira Unsupported");
            assert!(matches!(
                drive_res,
                SplitButtonOutcome::UnsupportedFeature { .. }
            ));
        }
        let disp = ctrl.on_window_closing(&mut dispatcher, &mut lifecycle);
        assert!(matches!(disp, UiCloseDisposition::CancelCloseAndDrainPlans { .. }));
    }

    // Valida também minimização (`WM_SIZE` / `SIZE_MINIMIZED`) suspendendo repaints sem fechar `--ui`.
    let mut min_life = UiLifecycleState::new();
    min_life.on_minimized_changed(true);
    assert!(min_life.is_minimized());
    assert!(min_life.are_repaints_suspended());
    assert!(!min_life.is_ui_exit_allowed());
    min_life.on_minimized_changed(false);
    assert!(!min_life.are_repaints_suspended());

    // Valida consultas IPC `GetConfig` / `SetConfig` e alertas de Windows 10 no `GetStatus`.
    router.set_wgc_yellow_border_mandatory(true);
    router.set_process_loopback_status(
        true,
        Some("Windows 10 build 19045: modo reduzido vídeo + microfone.".to_string()),
    );
    let snap = router.status_snapshot().unwrap();
    assert!(snap.wgc_yellow_border_mandatory);
    assert!(snap.process_loopback_reduced);
    assert!(snap.process_loopback_reason.is_some());

    let _ = fs::remove_dir_all(&out_dir);
    let _ = fs::remove_dir_all(&root_dir);
}

// ============================================================================
// 6. Hardware real (#[ignore] — validação no B10): D3D11 160×90 + WIC JPEG
// ============================================================================

#[test]
#[ignore = "Requer GPU D3D11 e WIC reais no Windows (validacao no lote B10)"]
fn hardware_d3d11_downscale_160x90_and_wic_jpeg_encode() {
    #[cfg(windows)]
    {
        use izanagi::capture::{
            D3D11ThumbnailScaler, ThumbnailGpuPollOutcome, ThumbnailGpuSubmitOutcome,
        };
        use izanagi::store::encode_bgra_to_jpeg_wic;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
            D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
            D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };

        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
            .expect("criar dispositivo D3D11 de hardware");
        }
        let device = device_opt.expect("ID3D11Device");
        let context = context_opt.expect("ID3D11DeviceContext");

        // Cria textura BGRA 1920×1080 sintética na GPU.
        let src_w = 1920u32;
        let src_h = 1080u32;
        let src_bgra = generate_synthetic_bgra_frame(src_w, src_h, 33);
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: src_w,
            Height: src_h,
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
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: src_bgra.as_ptr().cast(),
            SysMemPitch: src_w * 4,
            SysMemSlicePitch: 0,
        };
        let mut src_tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&tex_desc, Some(&init_data), Some(&mut src_tex_opt))
                .expect("criar textura BGRA 1920x1080");
        }
        let src_tex = src_tex_opt.expect("src_tex");

        // Reduz para 160×90 na GPU via D3D11 Video Processor + slot STAGING.
        let mut scaler = D3D11ThumbnailScaler::new(device, context).expect("D3D11ThumbnailScaler");
        let submit = scaler
            .submit_downscale_to_staging(
                &src_tex,
                src_w,
                src_h,
                false,
                ThumbnailSlotMeta {
                    session_id: 1,
                    segment_id: Some(1),
                    seq: 1,
                    generation: 1,
                    timestamp_ms: 5_000,
                },
            )
            .expect("submit downscale 160x90");
        assert!(matches!(submit, ThumbnailGpuSubmitOutcome::Submitted { .. }));

        let poll = scaler
            .readback_ready_bgra_blocking_for_test()
            .expect("readback staging");
        let bgra_160x90 = match poll {
            ThumbnailGpuPollOutcome::Ready {
                width,
                height,
                bgra_bytes,
                ..
            } => {
                assert_eq!(width, THUMBNAIL_WIDTH);
                assert_eq!(height, THUMBNAIL_HEIGHT);
                bgra_bytes
            }
            other => panic!("esperava Ready no readback, recebeu {other:?}"),
        };

        // Codifica 160×90 em JPEG real via WIC (`Win32_Graphics_Imaging`).
        let jpeg_bytes = encode_bgra_to_jpeg_wic(
            &bgra_160x90,
            THUMBNAIL_WIDTH,
            THUMBNAIL_HEIGHT,
            DEFAULT_THUMBNAIL_JPEG_QUALITY,
        )
        .expect("codificar JPEG via WIC");
        assert!(jpeg_bytes.len() > 256, "JPEG WIC muito pequeno: {} bytes", jpeg_bytes.len());

        // Decodifica de volta e verifica dimensões exatas 160×90 e conteúdo não nulo.
        let decoded = image::load_from_memory_with_format(&jpeg_bytes, image::ImageFormat::Jpeg)
            .expect("decodificar JPEG produzido pelo WIC");
        assert_eq!(decoded.width(), THUMBNAIL_WIDTH);
        assert_eq!(decoded.height(), THUMBNAIL_HEIGHT);
        assert!(
            decoded.to_rgb8().as_raw().iter().any(|&v| v > 16),
            "miniatura 160x90 produzida por D3D11 + WIC não pode estar toda preta"
        );
    }

    #[cfg(not(windows))]
    {
        panic!("teste de hardware D3D11 + WIC exige Windows x64");
    }
}
