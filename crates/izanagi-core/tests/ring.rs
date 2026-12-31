use izanagi_core::engine::actor::BreakReason;
use izanagi_core::engine::clock::{Clock, FakeClock};
use izanagi_core::engine::config::AppConfig;
use izanagi_core::media::{
    build_synthetic_fragment_tracks, parse_and_verify_fragment_m4s, validate_init_segment,
    AudioTrimMap, InitSegmentConfig, MediaError, TrackAudioTrim, SOURCE_MASK_DISCORD,
    SOURCE_MASK_GAME, TRACK_ID_DISCORD_AUDIO, TRACK_ID_GAME_AUDIO, TRACK_ID_MIC_AUDIO,
    TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use izanagi_core::store::{
    CreateExportPlanParams, CreateSaveLastParams, ExportDbState, ExportMode,
    FakeVolumeSpaceProvider, ManagedBufferRoot, NewSessionParams, PublishFragmentRequest,
    RetentionEngine, SegmentDbState, SegmentWriter, SessionDbState, StoreError, StoreIndex,
    ThumbnailPayload, DEFAULT_PLAN_TTL_MS,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("izanagi-ring-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("criar diretório temporário de teste");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn setup_session(
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    writer: &SegmentWriter,
    clock: &FakeClock,
    exe_key: &str,
    display_name: &str,
) -> (i64, InitSegmentConfig, [u8; 32]) {
    let game = index
        .upsert_game(exe_key, display_name)
        .expect("registrar jogo");
    let init_cfg = InitSegmentConfig::synthetic(1920, 1080);
    let config_hash = init_cfg.compute_config_hash_hex();
    let config_hash_bytes = init_cfg.compute_config_hash_bytes();

    let session = index
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: managed_root.dir_string(),
            init_path: "pending/init.mp4".to_string(),
            init_bytes: 0,
            started_utc_ms: clock.now_utc_ms(),
            qpc_origin: clock.now_qpc(),
            qpc_frequency: clock.qpc_frequency(),
            width: init_cfg.width,
            height: init_cfg.height,
            config_hash,
        })
        .expect("criar sessão");

    let written = writer
        .write_session_init(index, session.session_id, managed_root, &init_cfg)
        .expect("gravar init.mp4");
    assert!(written.abs_path.exists());
    assert!(written.size_bytes > 0);

    (session.session_id, init_cfg, config_hash_bytes)
}

fn publish_synthetic_segment(
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    writer: &SegmentWriter,
    session_id: i64,
    seq: u32,
    start_ms: u64,
    duration_ms: u64,
    session_start_utc_ms: i64,
    config_hash_sha256: [u8; 32],
    target_video_payload_bytes: usize,
    with_thumbnail: bool,
    awaiting_tail_export_ids: Vec<i64>,
) -> izanagi_core::store::PublishedSegment {
    let end_ms = start_ms + duration_ms;
    let start_utc_ms = session_start_utc_ms + start_ms as i64;
    let end_utc_ms = session_start_utc_ms + end_ms as i64;
    let base_video_pts_90k = start_ms.saturating_mul(90);
    let base_audio_pts_48k = start_ms.saturating_mul(48);
    // Usa duração compacta de amostras (até 2 s) para manter testes rápidos com framing BMFF real.
    let sample_span_ms = duration_ms.min(2_000);
    let tracks = build_synthetic_fragment_tracks(
        base_video_pts_90k,
        base_audio_pts_48k,
        sample_span_ms,
        target_video_payload_bytes.max(128),
    );
    let audio_trims = AudioTrimMap {
        game: TrackAudioTrim {
            start_samples: 0,
            end_samples: 0,
        },
        discord: TrackAudioTrim {
            start_samples: 0,
            end_samples: 0,
        },
        mic: TrackAudioTrim {
            start_samples: 0,
            end_samples: 0,
        },
        mix: TrackAudioTrim {
            start_samples: 1024,
            end_samples: 0,
        },
    };
    let thumbnails = if with_thumbnail {
        vec![ThumbnailPayload {
            timestamp_ms: start_ms,
            width: 320,
            height: 180,
            jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xFF, 0xD9],
        }]
    } else {
        Vec::new()
    };

    writer
        .write_and_publish_fragment(
            index,
            managed_root,
            &PublishFragmentRequest {
                session_id,
                seq,
                run_no: 1,
                break_reason: BreakReason::Initial,
                start_ms,
                end_ms,
                start_utc_ms,
                end_utc_ms,
                source_mask: SOURCE_MASK_GAME | SOURCE_MASK_DISCORD,
                audio_trims,
                config_hash_sha256,
                tracks,
                thumbnails,
                awaiting_tail_export_ids,
            },
        )
        .expect("publicar fragmento sintético")
}

#[test]
fn schema_wal_triggers_and_awaiting_tail_invariants() {
    let tmp = TempTestDir::new("schema");
    let db_path = tmp.path().join("index.sqlite");
    let mut index = StoreIndex::open(&db_path).expect("abrir índice SQLite");

    assert_eq!(index.user_version().unwrap(), 2);
    assert_eq!(index.journal_mode().unwrap().to_ascii_lowercase(), "wal");
    assert!(index.foreign_keys_enabled().unwrap());
    index.quick_check().expect("PRAGMA quick_check deve passar");
    index
        .checkpoint_passive()
        .expect("checkpoint PASSIVE deve funcionar");

    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-schema-test"))
        .expect("inicializar raiz do buffer");
    let writer = SegmentWriter::new();
    let clock = FakeClock::new_10mhz(1_700_000_000_000);

    let (session_id, _init_cfg, cfg_hash) =
        setup_session(&mut index, &managed_root, &writer, &clock, "c:\\games\\a.exe", "Game A");

    // Índice único `one_active` impede segunda sessão ativa simultânea.
    let game_b = index
        .upsert_game("c:\\games\\b.exe", "Game B")
        .expect("upsert jogo B");
    let dup_session = index.create_session(&NewSessionParams {
        game_id: game_b.game_id,
        root_path: managed_root.dir_string(),
        init_path: "s000002/init.mp4".to_string(),
        init_bytes: 0,
        started_utc_ms: clock.now_utc_ms(),
        qpc_origin: clock.now_qpc(),
        qpc_frequency: clock.qpc_frequency(),
        width: 1920,
        height: 1080,
        config_hash: "0".repeat(64),
    });
    assert!(
        matches!(dup_session, Err(StoreError::Sqlite(_))),
        "índice one_active deve bloquear segunda sessão ativa"
    );

    let seg1 = publish_synthetic_segment(
        &mut index,
        &managed_root,
        &writer,
        session_id,
        1,
        0,
        2_000,
        clock.now_utc_ms(),
        cfg_hash,
        4,
        true,
        Vec::new(),
    );

    // SaveLast entra em `awaiting_tail` com `tail_snapshot_path` explícito (Revisão 2.1).
    let save_last = index
        .create_save_last_export(&CreateSaveLastParams {
            request_key: "req-savelast-001".to_string(),
            session_id,
            game_name: "Game A".to_string(),
            in_ms: 0,
            out_ms: 4_000,
            mode: ExportMode::Mixed,
            local_path: "C:\\Clips\\game_a_last30s.mp4".to_string(),
            created_utc_ms: clock.now_utc_ms(),
            ready_segment_ids: vec![seg1.segment_id],
            tail_snapshot_path: Some("tails/tail_001.m4s".to_string()),
        })
        .expect("criar SaveLast em awaiting_tail");
    assert_eq!(save_last.state, ExportDbState::AwaitingTail);
    assert_eq!(
        save_last.tail_snapshot_path.as_deref(),
        Some("tails/tail_001.m4s")
    );
    assert_eq!(
        index.list_active_pins().unwrap(),
        vec![(save_last.export_id, seg1.segment_id)]
    );

    // Publicação do segmento de cauda já adiciona pin para o job `awaiting_tail` no mesmo commit.
    let seg2 = publish_synthetic_segment(
        &mut index,
        &managed_root,
        &writer,
        session_id,
        2,
        2_000,
        2_000,
        clock.now_utc_ms(),
        cfg_hash,
        4,
        false,
        vec![save_last.export_id],
    );
    assert_eq!(
        index.list_active_pins().unwrap(),
        vec![
            (save_last.export_id, seg1.segment_id),
            (save_last.export_id, seg2.segment_id)
        ]
    );

    // Promove `awaiting_tail -> queued`, depois `remuxing -> local_ready`.
    index
        .promote_awaiting_tail_to_queued(save_last.export_id, None, &[], clock.now_utc_ms() + 2_000)
        .expect("promover awaiting_tail -> queued");
    index
        .transition_export_state(
            save_last.export_id,
            ExportDbState::Remuxing,
            clock.now_utc_ms() + 2_100,
            None,
        )
        .expect("queued -> remuxing");
    index
        .transition_export_state(
            save_last.export_id,
            ExportDbState::LocalReady,
            clock.now_utc_ms() + 3_000,
            None,
        )
        .expect("remuxing -> local_ready");

    // Trigger `release_terminal_pins` deve zerar todos os pins de estados terminais.
    assert!(index.list_active_pins().unwrap().is_empty());
    assert_eq!(index.count_terminal_pins().unwrap(), 0);

    // Proibido reabrir estado terminal.
    let reopen = index.transition_export_state(
        save_last.export_id,
        ExportDbState::Queued,
        clock.now_utc_ms() + 4_000,
        None,
    );
    assert!(matches!(reopen, Err(StoreError::InvalidState(_))));
}

#[test]
fn real_bmff_init_and_fragment_uuid_sha256_roundtrip_and_tamper_detection() {
    let tmp = TempTestDir::new("bmff");
    let mut index = StoreIndex::open(&tmp.path().join("index.sqlite")).expect("abrir SQLite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-bmff-test"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();
    let clock = FakeClock::new_10mhz(1_700_000_000_000);

    let (session_id, _init_cfg, cfg_hash) =
        setup_session(&mut index, &managed_root, &writer, &clock, "c:\\games\\fps.exe", "FPS");

    // Verifica init.mp4 real gravado em disco com mp4-atom.
    let session = index.get_session(session_id).unwrap().unwrap();
    let init_abs = managed_root
        .resolve_safe_rel_path(&session.init_path)
        .expect("resolver init.mp4");
    let init_bytes = fs::read(&init_abs).expect("ler init.mp4");
    assert_eq!(init_bytes.len() as u64, session.init_bytes);
    let parsed_init = validate_init_segment(&init_bytes).expect("validar init.mp4 BMFF");
    assert!(parsed_init.has_avcc);
    assert_eq!(parsed_init.esds_count, 4);
    assert_eq!(
        parsed_init.track_ids,
        vec![
            TRACK_ID_VIDEO,
            TRACK_ID_GAME_AUDIO,
            TRACK_ID_DISCORD_AUDIO,
            TRACK_ID_MIC_AUDIO,
            TRACK_ID_MIX_AUDIO
        ]
    );
    assert_eq!(parsed_init.mvex_track_ids, parsed_init.track_ids);

    // Publica fragmento .m4s real com caixa privada uuid + SHA-256.
    let published = publish_synthetic_segment(
        &mut index,
        &managed_root,
        &writer,
        session_id,
        1,
        0,
        2_000,
        clock.now_utc_ms(),
        cfg_hash,
        8,
        true,
        Vec::new(),
    );
    assert_eq!(published.thumbnails_written, 1);

    let db_seg = index.get_segment(published.segment_id).unwrap().unwrap();
    assert_eq!(db_seg.state, SegmentDbState::Ready);
    assert_eq!(db_seg.metadata_version, 1);
    assert_eq!(db_seg.checksum.as_deref(), Some(published.checksum.as_str()));
    let parsed_trims = AudioTrimMap::from_json(db_seg.audio_trim_json.as_deref().unwrap())
        .expect("audio_trim_json deve conter as 4 chaves explícitas");
    assert_eq!(parsed_trims.mix.start_samples, 1024);

    // Verifica .m4s real lido do disco.
    let raw_m4s = fs::read(&published.abs_path).expect("ler .m4s");
    assert_eq!(raw_m4s.len() as u64, published.size_bytes);
    let verified = parse_and_verify_fragment_m4s(&raw_m4s).expect("verificar .m4s BMFF + UUID");
    assert_eq!(verified.sequence_number, 1);
    assert_eq!(verified.file_sha256_hex, published.checksum);
    assert_eq!(verified.metadata.session_id, session_id as u64);
    assert_eq!(verified.metadata.config_hash_sha256, cfg_hash);
    assert!(verified.tracks[0].first_sample_is_sync);
    assert_eq!(verified.tracks[0].track_id, TRACK_ID_VIDEO);

    // Adulteração de 1 byte na carga útil deve falhar no SHA-256 da caixa uuid.
    let mut tampered = raw_m4s.clone();
    let mid = tampered.len() / 2;
    tampered[mid] ^= 0xFF;
    let tamper_res = parse_and_verify_fragment_m4s(&tampered);
    assert!(
        matches!(
            tamper_res,
            Err(MediaError::DigestMismatch) | Err(MediaError::InvalidBox(_)) | Err(MediaError::Mp4Atom(_))
        ),
        "adulteração de payload deve ser rejeitada: {tamper_res:?}"
    );

    // Proteção de caminho seguro contra travessia e UNC.
    assert!(matches!(
        managed_root.resolve_safe_rel_path("../escape.m4s"),
        Err(StoreError::UnsafePath(_))
    ));
    assert!(matches!(
        managed_root.resolve_safe_rel_path("\\\\server\\share\\x.m4s"),
        Err(StoreError::UnsafePath(_))
    ));
}

#[test]
fn two_hour_fifo_time_retention_and_closed_session_cleanup_preserves_foreign_files() {
    let tmp = TempTestDir::new("two-hour-fifo");
    let mut index = StoreIndex::open(&tmp.path().join("index.sqlite")).expect("abrir SQLite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-2h-fifo"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();

    let t0_utc = 1_700_000_000_000i64;
    let clock = Arc::new(FakeClock::new_10mhz(t0_utc));
    let space = Arc::new(FakeVolumeSpaceProvider::new(100 * 1_000_000_000));
    let mut retention = RetentionEngine::new(clock.clone(), space);

    let mut cfg = AppConfig::default();
    cfg.retention_secs = 7_200; // 2 horas exatas
    cfg.max_buffer_bytes = 15 * 1_000_000_000;
    cfg.min_free_reserve_bytes = 2 * 1_000_000_000;

    let (session_id, _init_cfg, cfg_hash) =
        setup_session(&mut index, &managed_root, &writer, &clock, "c:\\games\\mmo.exe", "MMO");

    // Simula 2 horas e 10 minutos (130 segmentos de 60 s cada) sem espera real.
    let mut published_segments = Vec::with_capacity(130);
    for idx in 0..130u32 {
        let start_ms = u64::from(idx) * 60_000;
        let seg = publish_synthetic_segment(
            &mut index,
            &managed_root,
            &writer,
            session_id,
            idx + 1,
            start_ms,
            60_000,
            t0_utc,
            cfg_hash,
            2,
            false,
            Vec::new(),
        );
        published_segments.push(seg);
        clock.advance_secs(60);
    }

    // Em t = 130 min, os 10 primeiros segmentos (end_ms <= 10 min) devem expirar pela janela de 2 h.
    let report = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .expect("rodar manutenção FIFO de 2 h");
    assert_eq!(report.segments_evicted_by_time, 10);
    assert_eq!(report.segments_evicted_by_space, 0);
    assert!(!report.storage_pressure);
    assert!(!report.utc_expiry_suspended);

    let remaining = index.list_ready_segments_for_session(session_id).unwrap();
    assert_eq!(remaining.len(), 120);
    assert_eq!(remaining.first().unwrap().seq, 11);
    assert_eq!(remaining.last().unwrap().seq, 130);
    assert!(!published_segments[0].abs_path.exists());
    assert!(published_segments[10].abs_path.exists());

    // Fecha a sessão, cria um arquivo desconhecido dentro do diretório e expira toda a sessão.
    index
        .update_session_state(
            session_id,
            SessionDbState::Closed,
            Some(clock.now_utc_ms()),
            Some("game_exit"),
        )
        .expect("fechar sessão");

    let session_before = index.get_session(session_id).unwrap().unwrap();
    let init_abs = managed_root
        .resolve_safe_rel_path(&session_before.init_path)
        .unwrap();
    let foreign_file = init_abs.parent().unwrap().join("arquivo_usuario.txt");
    fs::write(&foreign_file, b"nao apagar").expect("criar arquivo desconhecido");

    clock.advance_secs(7_260);
    // Reiniciar e reservar um fragmento após 2h offline não consome o histórico.
    let mut restarted = RetentionEngine::new(clock.clone(), Arc::new(FakeVolumeSpaceProvider::new(100_000_000_000)));
    let resumed = restarted.run_maintenance(&mut index, &cfg, &managed_root, 32_000_000).unwrap();
    assert_eq!(resumed.segments_evicted_by_time, 0);
    assert_eq!(index.list_ready_segments_for_session(session_id).unwrap().len(), 120);
    let report2 = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .expect("limpar sessão fechada expirada");
    assert_eq!(report2.segments_evicted_by_time, 120);
    assert_eq!(report2.sessions_cleaned, 1);
    assert!(index.get_session(session_id).unwrap().is_none());
    assert!(!init_abs.exists(), "init.mp4 deve ser removido");
    assert!(
        foreign_file.exists(),
        "arquivo desconhecido fora do índice nunca pode ser apagado"
    );
}

#[test]
fn byte_cap_free_space_floor_storage_pressure_and_offline_volume() {
    let tmp = TempTestDir::new("space-cap");
    let mut index = StoreIndex::open(&tmp.path().join("index.sqlite")).expect("abrir SQLite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-space-cap"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();

    let t0_utc = 1_700_000_000_000i64;
    let clock = Arc::new(FakeClock::new_10mhz(t0_utc));
    let space = Arc::new(FakeVolumeSpaceProvider::new(10 * 1_000_000_000));
    let mut retention = RetentionEngine::new(clock.clone(), space.clone());

    let (session_id, _init_cfg, cfg_hash) =
        setup_session(&mut index, &managed_root, &writer, &clock, "c:\\games\\rpg.exe", "RPG");

    let mut segs = Vec::new();
    for i in 0..8u32 {
        let seg = publish_synthetic_segment(
            &mut index,
            &managed_root,
            &writer,
            session_id,
            i + 1,
            u64::from(i) * 2_000,
            2_000,
            t0_utc,
            cfg_hash,
            8,
            false,
            Vec::new(),
        );
        segs.push(seg);
        clock.advance_secs(2);
    }

    let managed_before = index.total_managed_bytes().unwrap();
    let per_seg = segs[0].size_bytes;
    assert!(managed_before > per_seg * 4);

    // 1) Teto de bytes: reduz max_buffer_bytes para caber apenas ~4 segmentos + init.
    let mut cfg = AppConfig::default();
    cfg.retention_secs = 7_200;
    cfg.max_buffer_bytes = managed_before.saturating_sub(per_seg * 3);
    cfg.min_free_reserve_bytes = 1_000_000;

    let rep_cap = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .expect("aplicar teto de bytes");
    assert!(rep_cap.segments_evicted_by_space >= 3);
    assert!(!rep_cap.storage_pressure);
    assert!(rep_cap.managed_bytes_after <= cfg.max_buffer_bytes);

    // 2) Piso de espaço livre: simula volume abaixo da reserva mínima.
    let rem_before_floor = index.list_ready_segments_for_session(session_id).unwrap();
    assert!(rem_before_floor.len() >= 3);
    cfg.max_buffer_bytes = 100 * 1_000_000;
    cfg.min_free_reserve_bytes = per_seg * 10;
    space.set_free_bytes(cfg.min_free_reserve_bytes - per_seg * 2);

    let rep_floor = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .expect("aplicar piso de espaço livre");
    assert!(rep_floor.segments_evicted_by_space >= 2);
    assert!(!rep_floor.storage_pressure);

    // 3) Pressão de armazenamento: pina TODOS os segmentos restantes e reduz espaço livre.
    let rem_to_pin: Vec<i64> = index
        .list_ready_segments_for_session(session_id)
        .unwrap()
        .into_iter()
        .map(|s| s.segment_id)
        .collect();
    assert!(!rem_to_pin.is_empty());

    let plan = retention
        .plans_mut()
        .create_plan(
            &mut index,
            CreateExportPlanParams {
                request_key: "req-pressure".to_string(),
                plan_id: "plan-pressure".to_string(),
                session_id,
                game_name: "RPG".to_string(),
                in_ms: 0,
                out_ms: 16_000,
                actual_in_ms: Some(0),
                actual_out_ms: Some(16_000),
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\rpg_pressure.mp4".to_string(),
                created_utc_ms: clock.now_utc_ms(),
                expires_utc_ms: clock.now_utc_ms() + DEFAULT_PLAN_TTL_MS as i64,
                segment_ids: rem_to_pin.clone(),
            },
            DEFAULT_PLAN_TTL_MS,
        )
        .expect("criar plano pinando todos os segmentos");
    retention
        .plans_mut()
        .confirm_plan(&mut index, "plan-pressure", "req-pressure")
        .expect("confirmar plano para queued");
    assert_eq!(plan.state, ExportDbState::Planning);

    space.set_free_bytes(1_000);
    let rep_pressure = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .expect("detectar pressão de armazenamento");
    assert!(rep_pressure.storage_pressure);
    assert_eq!(rep_pressure.segments_evicted_by_space, 0);
    assert_eq!(
        index
            .list_ready_segments_for_session(session_id)
            .unwrap()
            .len(),
        rem_to_pin.len(),
        "segmentos pinados nunca podem ser apagados mesmo em pressão"
    );

    // 4) Volume desconectado: sinaliza volume_offline sem apagar registros no SQLite.
    space.set_offline(true);
    let rep_offline = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .expect("volume desconectado não deve causar panic nem apagar registros");
    assert!(rep_offline.volume_offline);
    assert!(rep_offline.storage_pressure);
    assert_eq!(
        index
            .list_ready_segments_for_session(session_id)
            .unwrap()
            .len(),
        rem_to_pin.len()
    );
}

#[test]
fn concurrent_pins_across_all_active_states_and_zero_terminal_pins() {
    let tmp = TempTestDir::new("concurrent-pins");
    let mut index = StoreIndex::open(&tmp.path().join("index.sqlite")).expect("abrir SQLite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-pins"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();

    let t0_utc = 1_700_000_000_000i64;
    let clock = Arc::new(FakeClock::new_10mhz(t0_utc));
    let space = Arc::new(FakeVolumeSpaceProvider::new(100 * 1_000_000_000));
    let mut retention = RetentionEngine::new(clock.clone(), space);

    let (session_id, _init_cfg, cfg_hash) = setup_session(
        &mut index,
        &managed_root,
        &writer,
        &clock,
        "c:\\games\\arena.exe",
        "Arena",
    );

    let mut segs = Vec::new();
    for i in 0..5u32 {
        segs.push(publish_synthetic_segment(
            &mut index,
            &managed_root,
            &writer,
            session_id,
            i + 1,
            u64::from(i) * 2_000,
            2_000,
            t0_utc,
            cfg_hash,
            4,
            false,
            Vec::new(),
        ));
    }

    // segs[0]: sem pin (deve ser removido)
    // segs[1]: pinado por `planning`
    // segs[2]: pinado por `awaiting_tail`
    // segs[3]: pinado por `queued`
    // segs[4]: pinado por `remuxing`
    let plan_live = retention
        .plans_mut()
        .create_plan(
            &mut index,
            CreateExportPlanParams {
                request_key: "req-p1".to_string(),
                plan_id: "plan-p1".to_string(),
                session_id,
                game_name: "Arena".to_string(),
                in_ms: 2_000,
                out_ms: 4_000,
                actual_in_ms: None,
                actual_out_ms: None,
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\arena_p1.mp4".to_string(),
                created_utc_ms: clock.now_utc_ms(),
                expires_utc_ms: clock.now_utc_ms() + DEFAULT_PLAN_TTL_MS as i64,
                segment_ids: vec![segs[1].segment_id],
            },
            DEFAULT_PLAN_TTL_MS,
        )
        .unwrap();

    let exp_tail = index
        .create_save_last_export(&CreateSaveLastParams {
            request_key: "req-p2".to_string(),
            session_id,
            game_name: "Arena".to_string(),
            in_ms: 4_000,
            out_ms: 6_000,
            mode: ExportMode::Mixed,
            local_path: "C:\\Clips\\arena_p2.mp4".to_string(),
            created_utc_ms: clock.now_utc_ms(),
            ready_segment_ids: vec![segs[2].segment_id],
            tail_snapshot_path: None,
        })
        .unwrap();

    let exp_queued_plan = retention
        .plans_mut()
        .create_plan(
            &mut index,
            CreateExportPlanParams {
                request_key: "req-p3".to_string(),
                plan_id: "plan-p3".to_string(),
                session_id,
                game_name: "Arena".to_string(),
                in_ms: 6_000,
                out_ms: 8_000,
                actual_in_ms: None,
                actual_out_ms: None,
                mode: ExportMode::Editing,
                local_path: "C:\\Clips\\arena_p3.mp4".to_string(),
                created_utc_ms: clock.now_utc_ms(),
                expires_utc_ms: clock.now_utc_ms() + DEFAULT_PLAN_TTL_MS as i64,
                segment_ids: vec![segs[3].segment_id],
            },
            DEFAULT_PLAN_TTL_MS,
        )
        .unwrap();
    retention
        .plans_mut()
        .confirm_plan(&mut index, "plan-p3", "req-p3")
        .unwrap();

    let exp_remux_plan = retention
        .plans_mut()
        .create_plan(
            &mut index,
            CreateExportPlanParams {
                request_key: "req-p4".to_string(),
                plan_id: "plan-p4".to_string(),
                session_id,
                game_name: "Arena".to_string(),
                in_ms: 8_000,
                out_ms: 10_000,
                actual_in_ms: None,
                actual_out_ms: None,
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\arena_p4.mp4".to_string(),
                created_utc_ms: clock.now_utc_ms(),
                expires_utc_ms: clock.now_utc_ms() + DEFAULT_PLAN_TTL_MS as i64,
                segment_ids: vec![segs[4].segment_id],
            },
            DEFAULT_PLAN_TTL_MS,
        )
        .unwrap();
    retention
        .plans_mut()
        .confirm_plan(&mut index, "plan-p4", "req-p4")
        .unwrap();
    index
        .transition_export_state(
            exp_remux_plan.export_id,
            ExportDbState::Remuxing,
            clock.now_utc_ms(),
            None,
        )
        .unwrap();

    // Teto zerado força tentativa de remover tudo; apenas segs[0] (sem pin) deve sair.
    let mut cfg = AppConfig::default();
    cfg.max_buffer_bytes = 1;
    cfg.min_free_reserve_bytes = 1;

    let report = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .unwrap();
    assert_eq!(report.segments_evicted_by_space, 1);
    assert!(report.storage_pressure);
    assert!(!segs[0].abs_path.exists());
    for protected in &segs[1..] {
        assert!(protected.abs_path.exists());
    }

    // Conclui/cancela todos os jobs e garante zero pins terminais.
    retention
        .plans_mut()
        .cancel_plan(&mut index, plan_live.export_id)
        .unwrap();
    index
        .transition_export_state(
            exp_tail.export_id,
            ExportDbState::Failed,
            clock.now_utc_ms(),
            Some("tail_aborted"),
        )
        .unwrap();
    index
        .transition_export_state(
            exp_queued_plan.export_id,
            ExportDbState::Cancelled,
            clock.now_utc_ms(),
            None,
        )
        .unwrap();
    index
        .transition_export_state(
            exp_remux_plan.export_id,
            ExportDbState::LocalReady,
            clock.now_utc_ms(),
            None,
        )
        .unwrap();

    assert_eq!(index.count_terminal_pins().unwrap(), 0);
    assert!(index.list_active_pins().unwrap().is_empty());

    let report_after = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .unwrap();
    assert_eq!(report_after.segments_evicted_by_space, 4);
    assert!(index
        .list_ready_segments_for_session(session_id)
        .unwrap()
        .is_empty());
}

#[test]
fn unconfirmed_planning_delete_frees_pins_and_local_path_without_unique_collision() {
    let tmp = TempTestDir::new("plan-delete");
    let mut index = StoreIndex::open(&tmp.path().join("index.sqlite")).expect("abrir SQLite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-plan-del"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();

    let t0_utc = 1_700_000_000_000i64;
    let clock = Arc::new(FakeClock::new_10mhz(t0_utc));
    let space = Arc::new(FakeVolumeSpaceProvider::new(100 * 1_000_000_000));
    let mut retention = RetentionEngine::new(clock.clone(), space);

    let (session_id, _init_cfg, cfg_hash) = setup_session(
        &mut index,
        &managed_root,
        &writer,
        &clock,
        "c:\\games\\racer.exe",
        "Racer",
    );
    let seg1 = publish_synthetic_segment(
        &mut index,
        &managed_root,
        &writer,
        session_id,
        1,
        0,
        2_000,
        t0_utc,
        cfg_hash,
        4,
        false,
        Vec::new(),
    );

    let shared_local_path = "C:\\Clips\\racer_highlight.mp4";

    // 1) Cria plano e cancela -> DELETE real (não polui `exports`, libera pins e `UNIQUE(local_path)`).
    let p1 = retention
        .plans_mut()
        .create_plan(
            &mut index,
            CreateExportPlanParams {
                request_key: "req-racer-1".to_string(),
                plan_id: "plan-racer-1".to_string(),
                session_id,
                game_name: "Racer".to_string(),
                in_ms: 0,
                out_ms: 2_000,
                actual_in_ms: Some(0),
                actual_out_ms: Some(2_000),
                mode: ExportMode::Mixed,
                local_path: shared_local_path.to_string(),
                created_utc_ms: clock.now_utc_ms(),
                expires_utc_ms: clock.now_utc_ms() + DEFAULT_PLAN_TTL_MS as i64,
                segment_ids: vec![seg1.segment_id],
            },
            DEFAULT_PLAN_TTL_MS,
        )
        .unwrap();
    assert_eq!(index.count_exports().unwrap(), 1);
    assert_eq!(index.list_active_pins().unwrap().len(), 1);

    let deleted = retention
        .plans_mut()
        .cancel_plan(&mut index, p1.export_id)
        .unwrap();
    assert!(deleted);
    assert!(index.get_export(p1.export_id).unwrap().is_none());
    assert_eq!(index.count_exports().unwrap(), 0);
    assert!(index.list_active_pins().unwrap().is_empty());

    // 2) Replanejamento imediato com o MESMO `local_path` não colide com `UNIQUE(local_path)`.
    let p2 = retention
        .plans_mut()
        .create_plan(
            &mut index,
            CreateExportPlanParams {
                request_key: "req-racer-2".to_string(),
                plan_id: "plan-racer-2".to_string(),
                session_id,
                game_name: "Racer".to_string(),
                in_ms: 0,
                out_ms: 2_000,
                actual_in_ms: Some(0),
                actual_out_ms: Some(2_000),
                mode: ExportMode::Mixed,
                local_path: shared_local_path.to_string(),
                created_utc_ms: clock.now_utc_ms(),
                expires_utc_ms: clock.now_utc_ms() + DEFAULT_PLAN_TTL_MS as i64,
                segment_ids: vec![seg1.segment_id],
            },
            DEFAULT_PLAN_TTL_MS,
        )
        .expect("replanejar mesmo local_path após cancelamento deve funcionar");

    // 3) Desconexão abrupta da UI executa DELETE de todos os planos vivos não confirmados.
    let disconnected_deleted = retention
        .plans_mut()
        .on_ui_disconnected(&mut index)
        .unwrap();
    assert_eq!(disconnected_deleted, 1);
    assert!(index.get_export(p2.export_id).unwrap().is_none());
    assert_eq!(index.count_exports().unwrap(), 0);
    assert!(index.list_active_pins().unwrap().is_empty());

    // 4) Terceira tentativa no mesmo `local_path`, confirmada com sucesso + confirmação idempotente.
    let p3 = retention
        .plans_mut()
        .create_plan(
            &mut index,
            CreateExportPlanParams {
                request_key: "req-racer-3".to_string(),
                plan_id: "plan-racer-3".to_string(),
                session_id,
                game_name: "Racer".to_string(),
                in_ms: 0,
                out_ms: 2_000,
                actual_in_ms: Some(0),
                actual_out_ms: Some(2_000),
                mode: ExportMode::Mixed,
                local_path: shared_local_path.to_string(),
                created_utc_ms: clock.now_utc_ms(),
                expires_utc_ms: clock.now_utc_ms() + DEFAULT_PLAN_TTL_MS as i64,
                segment_ids: vec![seg1.segment_id],
            },
            DEFAULT_PLAN_TTL_MS,
        )
        .unwrap();

    let confirmed_id = retention
        .plans_mut()
        .confirm_plan(&mut index, "plan-racer-3", "req-racer-3")
        .unwrap();
    assert_eq!(confirmed_id, p3.export_id);
    assert_eq!(
        index.get_export(confirmed_id).unwrap().unwrap().state,
        ExportDbState::Queued
    );
    // Repetição idempotente retorna o mesmo export_id.
    let confirmed_again = retention
        .plans_mut()
        .confirm_plan(&mut index, "plan-racer-3", "req-racer-3")
        .unwrap();
    assert_eq!(confirmed_again, p3.export_id);
}

#[test]
fn manual_utc_forward_jump_suspends_time_fifo_and_preserves_live_monotonic_plan() {
    let tmp = TempTestDir::new("utc-jump");
    let mut index = StoreIndex::open(&tmp.path().join("index.sqlite")).expect("abrir SQLite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-utc-jump"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();

    let t0_utc = 1_700_000_000_000i64;
    let clock = Arc::new(FakeClock::new_10mhz(t0_utc));
    let space = Arc::new(FakeVolumeSpaceProvider::new(100 * 1_000_000_000));
    let mut retention = RetentionEngine::new(clock.clone(), space);

    let (session_id, _init_cfg, cfg_hash) = setup_session(
        &mut index,
        &managed_root,
        &writer,
        &clock,
        "c:\\games\\strategy.exe",
        "Strategy",
    );

    let mut segs = Vec::new();
    for i in 0..5u32 {
        segs.push(publish_synthetic_segment(
            &mut index,
            &managed_root,
            &writer,
            session_id,
            i + 1,
            u64::from(i) * 2_000,
            2_000,
            t0_utc,
            cfg_hash,
            6,
            false,
            Vec::new(),
        ));
    }

    // Cria plano vivo com TTL monotônico de 60 s pinando segs[3] e segs[4].
    let plan = retention
        .plans_mut()
        .create_plan(
            &mut index,
            CreateExportPlanParams {
                request_key: "req-utc-jump".to_string(),
                plan_id: "plan-utc-jump".to_string(),
                session_id,
                game_name: "Strategy".to_string(),
                in_ms: 6_000,
                out_ms: 10_000,
                actual_in_ms: Some(6_000),
                actual_out_ms: Some(10_000),
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\strategy_utc.mp4".to_string(),
                created_utc_ms: clock.now_utc_ms(),
                expires_utc_ms: clock.now_utc_ms() + DEFAULT_PLAN_TTL_MS as i64,
                segment_ids: vec![segs[3].segment_id, segs[4].segment_id],
            },
            DEFAULT_PLAN_TTL_MS,
        )
        .unwrap();

    // Avança apenas 10 s no relógio monotônico, mas usuário adianta o relógio do Windows em +2 h!
    clock.advance_secs(10);
    clock.jump_utc_ms(2 * 3_600_000);
    assert!(
        clock.now_utc_ms() > plan.expires_utc_ms.unwrap(),
        "UTC atual já ultrapassou expires_utc_ms"
    );

    let mut cfg = AppConfig::default();
    cfg.retention_secs = 7_200;
    cfg.max_buffer_bytes = 15 * 1_000_000_000;
    cfg.min_free_reserve_bytes = 2 * 1_000_000_000;

    let report = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .unwrap();
    assert!(report.utc_jump_detected_ms.is_some());
    assert!(report.utc_expiry_suspended);
    assert!(retention.is_utc_expiry_suspended());
    assert_eq!(
        report.segments_evicted_by_time, 0,
        "expiração FIFO por idade deve ficar suspensa após salto UTC"
    );
    assert_eq!(
        report.expired_plans_deleted, 0,
        "salto UTC não pode derrubar plano vivo governado pelo relógio monotônico"
    );
    assert!(retention.plans().contains_export(plan.export_id));
    assert_eq!(
        index.get_export(plan.export_id).unwrap().unwrap().state,
        ExportDbState::Planning
    );
    assert_eq!(index.list_active_pins().unwrap().len(), 2);

    // Mesmo com expiração por idade suspensa, o teto de bytes continua protegendo o disco
    // e respeitando os pins do plano vivo.
    let total_now = index.total_managed_bytes().unwrap();
    cfg.max_buffer_bytes = total_now.saturating_sub(segs[0].size_bytes * 2);
    let rep_cap = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .unwrap();
    assert!(rep_cap.utc_expiry_suspended);
    assert!(rep_cap.segments_evicted_by_space >= 2);
    assert!(segs[3].abs_path.exists());
    assert!(segs[4].abs_path.exists());

    // Agora avança +55 s no relógio monotônico (total 65 s > 60 s): TTL monotônico vence
    // e executa DELETE do plano + libera seus pins!
    clock.advance_secs(55);
    cfg.max_buffer_bytes = 15 * 1_000_000_000;
    let rep_ttl = retention
        .run_maintenance(&mut index, &cfg, &managed_root, 0)
        .unwrap();
    assert_eq!(rep_ttl.expired_plans_deleted, 1);
    assert!(index.get_export(plan.export_id).unwrap().is_none());
    assert_eq!(index.count_exports().unwrap(), 0);
    assert!(index.list_active_pins().unwrap().is_empty());

    // Por fim, valida que a limpeza por `expires_utc_ms` existe exclusivamente para recuperação pós-crash.
    let stale_plan = index
        .create_export_plan(&CreateExportPlanParams {
            request_key: "req-recovery-only".to_string(),
            plan_id: "plan-recovery-only".to_string(),
            session_id,
            game_name: "Strategy".to_string(),
            in_ms: 6_000,
            out_ms: 10_000,
            actual_in_ms: None,
            actual_out_ms: None,
            mode: ExportMode::Mixed,
            local_path: "C:\\Clips\\strategy_utc.mp4".to_string(),
            created_utc_ms: t0_utc,
            expires_utc_ms: t0_utc + 60_000,
            segment_ids: vec![segs[3].segment_id],
        })
        .expect("reusar local_path após DELETE por TTL");
    let recovered = index
        .delete_expired_plans_by_utc_for_recovery(t0_utc + 120_000)
        .unwrap();
    assert_eq!(recovered, vec![stale_plan.export_id]);
    assert!(index.get_export(stale_plan.export_id).unwrap().is_none());
}
