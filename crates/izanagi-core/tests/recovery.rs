use izanagi_core::engine::actor::BreakReason;
use izanagi_core::engine::clock::{Clock, FakeClock};
use izanagi_core::media::{
    build_fragment_m4s, build_synthetic_fragment_tracks, AudioTrimMap, FragmentMetadataInput,
    InitSegmentConfig, TrackAudioTrim, SOURCE_MASK_DISCORD, SOURCE_MASK_GAME,
};
use izanagi_core::store::{
    recover_store, CreateExportPlanParams, CreateSaveLastParams, ExportDbState, ExportMode,
    ManagedBufferRoot, NewSessionParams, PrepareSegmentParams, PublishFragmentRequest,
    RecoveryOptions, ReserveSegmentParams, SegmentDbState, SegmentWriter, SessionDbState,
    StoreIndex, ThumbnailPayload, OWNERSHIP_MARKER_FILENAME,
};
use rusqlite::{params, Connection};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(prefix: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("izanagi-recovery-{prefix}-{pid}-{id}"));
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

fn default_trims() -> AudioTrimMap {
    AudioTrimMap {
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
            start_samples: 512,
            end_samples: 0,
        },
    }
}

fn setup_session(
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    writer: &SegmentWriter,
    clock: &FakeClock,
    exe_key: &str,
    display_name: &str,
) -> (i64, [u8; 32]) {
    let game = index
        .upsert_game(exe_key, display_name)
        .expect("registrar jogo");
    let init_cfg = InitSegmentConfig::synthetic(1920, 1080);
    let config_hash_hex = init_cfg.compute_config_hash_hex();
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
            config_hash: config_hash_hex,
        })
        .expect("criar sessão");

    writer
        .write_session_init(index, session.session_id, managed_root, &init_cfg)
        .expect("gravar init.mp4");

    (session.session_id, config_hash_bytes)
}

fn publish_segment(
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    writer: &SegmentWriter,
    session_id: i64,
    seq: u32,
    start_ms: u64,
    duration_ms: u64,
    session_start_utc_ms: i64,
    config_hash_sha256: [u8; 32],
    with_thumbnail: bool,
) -> izanagi_core::store::PublishedSegment {
    let end_ms = start_ms + duration_ms;
    let tracks = build_synthetic_fragment_tracks(
        start_ms.saturating_mul(90),
        start_ms.saturating_mul(48),
        duration_ms,
        512,
    );
    let thumbnails = if with_thumbnail {
        vec![ThumbnailPayload {
            timestamp_ms: start_ms,
            width: 160,
            height: 90,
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
                start_utc_ms: session_start_utc_ms + start_ms as i64,
                end_utc_ms: session_start_utc_ms + end_ms as i64,
                source_mask: SOURCE_MASK_GAME | SOURCE_MASK_DISCORD,
                audio_trims: default_trims(),
                config_hash_sha256,
                tracks,
                thumbnails,
                awaiting_tail_export_ids: Vec::new(),
            },
        )
        .expect("publicar segmento sintético")
}

#[test]
fn ready_media_is_preserved_even_when_verification_reports_damage() {
    let tmp = TempTestDir::new("integrity");
    let db_path = tmp.path().join("index.sqlite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-rec-integrity"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();
    let t0_utc = 1_700_000_000_000i64;
    let clock = FakeClock::new_10mhz(t0_utc);

    let (session_id, cfg_hash, seg1, seg2, seg3, seg4, writing_ok_id, writing_bad_id) = {
        let mut index = StoreIndex::open(&db_path).expect("abrir SQLite");
        let (sid, cfg_hash) = setup_session(
            &mut index,
            &managed_root,
            &writer,
            &clock,
            "c:\\games\\shooter.exe",
            "Shooter",
        );

        let s1 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            1,
            0,
            2_000,
            t0_utc,
            cfg_hash,
            true,
        );
        let s2 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            2,
            2_000,
            2_000,
            t0_utc,
            cfg_hash,
            false,
        );
        let s3 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            3,
            4_000,
            2_000,
            t0_utc,
            cfg_hash,
            false,
        );
        let s4 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            4,
            6_000,
            2_000,
            t0_utc,
            cfg_hash,
            false,
        );

        // 1) Simula queda após rename `.m4s.part -> .m4s` mas antes de `commit_segment_ready`
        //    (linha em `writing` com `metadata_version=1` e arquivo `.m4s` íntegro).
        let seq5_rel = format!("s{sid:06}/000005.m4s");
        let w_ok_id = index
            .reserve_segment_writing(&ReserveSegmentParams {
                session_id: sid,
                seq: 5,
                run_no: 1,
                break_reason: BreakReason::Initial,
                provisional_start_ms: 8_000,
                provisional_end_ms: 10_000,
                provisional_start_utc_ms: t0_utc + 8_000,
                provisional_end_utc_ms: t0_utc + 10_000,
                rel_path: seq5_rel.clone(),
                source_mask: SOURCE_MASK_GAME,
            })
            .unwrap();
        let tracks5 = build_synthetic_fragment_tracks(8_000 * 90, 8_000 * 48, 2_000, 512);
        let built5 = build_fragment_m4s(
            &tracks5,
            &FragmentMetadataInput {
                session_id: sid as u64,
                seq: 5,
                run_no: 1,
                start_ms: 8_000,
                end_ms: 10_000,
                start_utc_ms: t0_utc + 8_000,
                end_utc_ms: t0_utc + 10_000,
                break_reason: BreakReason::Initial,
                source_mask: SOURCE_MASK_GAME,
                audio_trims: default_trims(),
                config_hash_sha256: cfg_hash,
            },
        )
        .unwrap();
        index
            .prepare_segment(&PrepareSegmentParams {
                segment_id: w_ok_id,
                start_ms: 8_000,
                end_ms: 10_000,
                start_utc_ms: t0_utc + 8_000,
                end_utc_ms: t0_utc + 10_000,
                size_bytes: built5.size_bytes,
                checksum: built5.file_sha256_hex.clone(),
                source_mask: SOURCE_MASK_GAME,
                audio_trims: default_trims(),
            })
            .unwrap();
        let seq5_abs = managed_root.resolve_safe_rel_path(&seq5_rel).unwrap();
        fs::write(&seq5_abs, &built5.bytes).unwrap();

        // 2) Simula queda no meio da gravação `.m4s.part` (sem arquivo final `.m4s`).
        let seq6_rel = format!("s{sid:06}/000006.m4s");
        let w_bad_id = index
            .reserve_segment_writing(&ReserveSegmentParams {
                session_id: sid,
                seq: 6,
                run_no: 1,
                break_reason: BreakReason::Initial,
                provisional_start_ms: 10_000,
                provisional_end_ms: 12_000,
                provisional_start_utc_ms: t0_utc + 10_000,
                provisional_end_utc_ms: t0_utc + 12_000,
                rel_path: seq6_rel.clone(),
                source_mask: SOURCE_MASK_GAME,
            })
            .unwrap();
        let seq6_part = managed_root
            .resolve_safe_rel_path(&format!("{seq6_rel}.part"))
            .unwrap();
        fs::write(&seq6_part, b"parcial-incompleto").unwrap();

        (sid, cfg_hash, s1, s2, s3, s4, w_ok_id, w_bad_id)
    };
    let _ = cfg_hash;

    // Corrupção 1 (seg2): truncamento no meio do arquivo `.m4s`.
    let raw2 = fs::read(&seg2.abs_path).unwrap();
    fs::write(&seg2.abs_path, &raw2[..raw2.len() / 2]).unwrap();

    // Corrupção 2 (seg3): alteração de 1 byte no payload (invalida SHA-256 na caixa privada `uuid`).
    let mut raw3 = fs::read(&seg3.abs_path).unwrap();
    let mid = raw3.len() / 2;
    raw3[mid] ^= 0xFF;
    fs::write(&seg3.abs_path, &raw3).unwrap();

    // Corrupção 3 (seg4): divergência de metadados entre SQLite e caixa privada `uuid` no disco.
    {
        let raw_conn = Connection::open(&db_path).unwrap();
        raw_conn
            .execute(
                "UPDATE segments SET end_ms = end_ms + 500 WHERE segment_id = ?1",
                params![seg4.segment_id],
            )
            .unwrap();
    }

    let report = recover_store(&db_path, &managed_root, &RecoveryOptions::new(t0_utc + 30_000))
        .expect("recuperação pós-crash deve concluir");

    assert!(report.sqlite_quick_check_ok);
    assert_eq!(report.interrupted_sessions, 1);
    assert_eq!(report.segments_writing_recovered_ready, 1);
    assert_eq!(report.segments_writing_discarded, 1);
    assert_eq!(report.segments_ready_verified, 1); // seg1 (writing_ok contabilizado em segments_writing_recovered_ready)
    assert_eq!(report.segments_ready_corrupted_or_missing, 3); // seg2, seg3, seg4

    let index = StoreIndex::open(&db_path).unwrap();
    index.quick_check().unwrap();
    assert_eq!(
        index.get_session(session_id).unwrap().unwrap().state,
        SessionDbState::Interrupted
    );

    // seg1 íntegro e seg5 recuperado permanecem `ready` e no disco.
    assert_eq!(
        index.get_segment(seg1.segment_id).unwrap().unwrap().state,
        SegmentDbState::Ready
    );
    assert!(seg1.abs_path.exists());
    assert_eq!(
        index.get_segment(writing_ok_id).unwrap().unwrap().state,
        SegmentDbState::Ready
    );
    assert!(index.get_segment(writing_bad_id).unwrap().is_none());

    for bad in [&seg2, &seg3, &seg4] {
        assert_eq!(index.get_segment(bad.segment_id).unwrap().unwrap().state, SegmentDbState::Ready);
        assert!(bad.abs_path.exists());
    }

    let ready_list = index.list_ready_segments_for_session(session_id).unwrap();
    let seqs: Vec<u32> = ready_list.into_iter().map(|s| s.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4, 5]);
}

#[test]
fn only_orphan_temporaries_removed_while_media_and_user_files_preserved() {
    let tmp = TempTestDir::new("orphans");
    let db_path = tmp.path().join("index.sqlite");
    let export_root = tmp.path().join("Exports");
    fs::create_dir_all(&export_root).unwrap();

    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-rec-orphans"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();
    let t0_utc = 1_700_000_000_000i64;
    let clock = FakeClock::new_10mhz(t0_utc);

    let (session_id, seg1) = {
        let mut index = StoreIndex::open(&db_path).unwrap();
        let (sid, cfg_hash) = setup_session(
            &mut index,
            &managed_root,
            &writer,
            &clock,
            "c:\\games\\indie.exe",
            "Indie",
        );
        let s1 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            1,
            0,
            2_000,
            t0_utc,
            cfg_hash,
            true,
        );
        (sid, s1)
    };

    let sess_dir = managed_root
        .resolve_safe_rel_path(&format!("s{session_id:06}"))
        .unwrap();
    let thumbs_dir = sess_dir.join("thumbs");
    fs::create_dir_all(&thumbs_dir).unwrap();

    // Arquivos órfãos gerenciados fora do índice.
    let orphan_m4s = sess_dir.join("000999.m4s");
    let orphan_part = sess_dir.join("000002.m4s.part");
    let orphan_tmp = sess_dir.join("leftover.tmp");
    let orphan_thumb = thumbs_dir.join("999999-0.jpg");
    let orphan_export_part = export_root.join("clip_interrompido.mp4.part");
    let orphan_export_tmp = export_root.join("clip_interrompido.mp4.tmp");

    fs::write(&orphan_m4s, b"orphan m4s").unwrap();
    fs::write(&orphan_part, b"orphan part").unwrap();
    fs::write(&orphan_tmp, b"orphan tmp").unwrap();
    fs::write(&orphan_thumb, b"orphan jpg").unwrap();
    fs::write(&orphan_export_part, b"partial mp4").unwrap();
    fs::write(&orphan_export_tmp, b"tmp mp4").unwrap();

    // Arquivo de terceiro fora dos padrões gerenciados: não deve ser apagado.
    let user_note = sess_dir.join("nota_usuario.txt");
    fs::write(&user_note, b"preservar").unwrap();

    let report = recover_store(
        &db_path,
        &managed_root,
        &RecoveryOptions::new(t0_utc + 10_000).with_export_root(export_root.clone()),
    )
    .expect("recuperação de órfãos");

    assert_eq!(report.orphan_files_removed, 4);
    assert!(orphan_m4s.exists());
    assert!(!orphan_part.exists());
    assert!(!orphan_tmp.exists());
    assert!(orphan_thumb.exists());
    assert!(!orphan_export_part.exists());
    assert!(!orphan_export_tmp.exists());

    // Íntegros e marcador preservados.
    assert!(seg1.abs_path.exists());
    assert!(sess_dir.join("init.mp4").exists());
    assert!(managed_root.dir().join(OWNERSHIP_MARKER_FILENAME).exists());
    assert!(user_note.exists());
}

#[test]
fn expired_planning_deleted_via_expires_utc_ms_frees_pins_and_local_path() {
    let tmp = TempTestDir::new("planning-expiry");
    let db_path = tmp.path().join("index.sqlite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-rec-plan"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();
    let t0_utc = 1_700_000_000_000i64;
    let clock = FakeClock::new_10mhz(t0_utc);

    let (session_id, seg1, expired_id, fresh_id) = {
        let mut index = StoreIndex::open(&db_path).unwrap();
        let (sid, cfg_hash) = setup_session(
            &mut index,
            &managed_root,
            &writer,
            &clock,
            "c:\\games\\moba.exe",
            "MOBA",
        );
        let s1 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            1,
            0,
            2_000,
            t0_utc,
            cfg_hash,
            false,
        );

        let expired = index
            .create_export_plan(&CreateExportPlanParams {
                request_key: "req-plan-expired".to_string(),
                plan_id: "plan-expired".to_string(),
                session_id: sid,
                game_name: "MOBA".to_string(),
                in_ms: 0,
                out_ms: 2_000,
                actual_in_ms: Some(0),
                actual_out_ms: Some(2_000),
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\moba_reusable.mp4".to_string(),
                created_utc_ms: t0_utc,
                expires_utc_ms: t0_utc + 60_000,
                segment_ids: vec![s1.segment_id],
            })
            .unwrap();

        let fresh = index
            .create_export_plan(&CreateExportPlanParams {
                request_key: "req-plan-fresh".to_string(),
                plan_id: "plan-fresh".to_string(),
                session_id: sid,
                game_name: "MOBA".to_string(),
                in_ms: 0,
                out_ms: 2_000,
                actual_in_ms: Some(0),
                actual_out_ms: Some(2_000),
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\moba_still_valid.mp4".to_string(),
                created_utc_ms: t0_utc,
                expires_utc_ms: t0_utc + 300_000,
                segment_ids: vec![s1.segment_id],
            })
            .unwrap();

        (sid, s1, expired.export_id, fresh.export_id)
    };

    // Pós-crash em t0 + 120 s: apenas `expired` venceu por `expires_utc_ms <= now_utc_ms`.
    let report = recover_store(
        &db_path,
        &managed_root,
        &RecoveryOptions::new(t0_utc + 120_000),
    )
    .expect("recuperação de planos planning");
    assert_eq!(report.expired_plans_deleted, 1);

    let mut index = StoreIndex::open(&db_path).unwrap();
    assert!(
        index.get_export(expired_id).unwrap().is_none(),
        "plano planning vencido deve ser removido via DELETE"
    );
    assert_eq!(
        index.get_export(fresh_id).unwrap().unwrap().state,
        ExportDbState::Planning
    );
    assert_eq!(
        index.list_active_pins().unwrap(),
        vec![(fresh_id, seg1.segment_id)]
    );

    // Reutilizar o mesmo `local_path` não pode colidir com `UNIQUE(local_path)`.
    let replanned = index
        .create_export_plan(&CreateExportPlanParams {
            request_key: "req-plan-reused".to_string(),
            plan_id: "plan-reused".to_string(),
            session_id,
            game_name: "MOBA".to_string(),
            in_ms: 0,
            out_ms: 2_000,
            actual_in_ms: Some(0),
            actual_out_ms: Some(2_000),
            mode: ExportMode::Mixed,
            local_path: "C:\\Clips\\moba_reusable.mp4".to_string(),
            created_utc_ms: t0_utc + 120_000,
            expires_utc_ms: t0_utc + 180_000,
            segment_ids: vec![seg1.segment_id],
        })
        .expect("local_path liberado por DELETE pós-crash deve ser reutilizável");
    assert_eq!(replanned.state, ExportDbState::Planning);
}

#[test]
fn awaiting_tail_without_or_with_corrupt_snapshot_fails_explicitly_never_truncates() {
    let tmp = TempTestDir::new("awaiting-tail");
    let db_path = tmp.path().join("index.sqlite");
    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-rec-tail"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();
    let t0_utc = 1_700_000_000_000i64;
    let clock = FakeClock::new_10mhz(t0_utc);

    let (
        exp_no_snapshot_id,
        exp_corrupt_snapshot_id,
        exp_valid_snapshot_id,
        seg1_id,
        corrupt_tail_abs,
        valid_tail_abs,
    ) = {
        let mut index = StoreIndex::open(&db_path).unwrap();
        let (sid, cfg_hash) = setup_session(
            &mut index,
            &managed_root,
            &writer,
            &clock,
            "c:\\games\\br.exe",
            "BattleRoyale",
        );
        let s1 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            1,
            0,
            2_000,
            t0_utc,
            cfg_hash,
            false,
        );

        // Caso A: SaveLast interrompido em `awaiting_tail` sem `tail_snapshot_path`.
        let exp_a = index
            .create_save_last_export(&CreateSaveLastParams {
                request_key: "req-tail-none".to_string(),
                session_id: sid,
                game_name: "BattleRoyale".to_string(),
                in_ms: 0,
                out_ms: 3_500,
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\br_tail_missing.mp4".to_string(),
                created_utc_ms: t0_utc,
                ready_segment_ids: vec![s1.segment_id],
                tail_snapshot_path: None,
            })
            .unwrap();

        // Caso B: SaveLast em `awaiting_tail` com `tail_snapshot_path` corrompido/truncado.
        let corrupt_rel = format!("s{sid:06}/tail_corrupt.m4s");
        let corrupt_abs = managed_root.resolve_safe_rel_path(&corrupt_rel).unwrap();
        fs::write(&corrupt_abs, b"nao e um fragmento bmff valido").unwrap();
        let exp_b = index
            .create_save_last_export(&CreateSaveLastParams {
                request_key: "req-tail-corrupt".to_string(),
                session_id: sid,
                game_name: "BattleRoyale".to_string(),
                in_ms: 0,
                out_ms: 3_500,
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\br_tail_corrupt.mp4".to_string(),
                created_utc_ms: t0_utc,
                ready_segment_ids: vec![s1.segment_id],
                tail_snapshot_path: Some(corrupt_rel),
            })
            .unwrap();

        // Caso C: SaveLast em `awaiting_tail` com snapshot BMFF + UUID + SHA-256 íntegro.
        let valid_rel = format!("s{sid:06}/tail_valid.m4s");
        let valid_abs = managed_root.resolve_safe_rel_path(&valid_rel).unwrap();
        let tail_tracks = build_synthetic_fragment_tracks(2_000 * 90, 2_000 * 48, 1_500, 512);
        let built_tail = build_fragment_m4s(
            &tail_tracks,
            &FragmentMetadataInput {
                session_id: sid as u64,
                seq: 2,
                run_no: 1,
                start_ms: 2_000,
                end_ms: 3_500,
                start_utc_ms: t0_utc + 2_000,
                end_utc_ms: t0_utc + 3_500,
                break_reason: BreakReason::Initial,
                source_mask: SOURCE_MASK_GAME,
                audio_trims: default_trims(),
                config_hash_sha256: cfg_hash,
            },
        )
        .unwrap();
        fs::write(&valid_abs, &built_tail.bytes).unwrap();
        let exp_c = index
            .create_save_last_export(&CreateSaveLastParams {
                request_key: "req-tail-valid".to_string(),
                session_id: sid,
                game_name: "BattleRoyale".to_string(),
                in_ms: 0,
                out_ms: 3_500,
                mode: ExportMode::Mixed,
                local_path: "C:\\Clips\\br_tail_ok.mp4".to_string(),
                created_utc_ms: t0_utc,
                ready_segment_ids: vec![s1.segment_id],
                tail_snapshot_path: Some(valid_rel),
            })
            .unwrap();

        (
            exp_a.export_id,
            exp_b.export_id,
            exp_c.export_id,
            s1.segment_id,
            corrupt_abs,
            valid_abs,
        )
    };

    let report = recover_store(
        &db_path,
        &managed_root,
        &RecoveryOptions::new(t0_utc + 20_000),
    )
    .expect("recuperação de SaveLast awaiting_tail");

    assert_eq!(report.awaiting_tail_failed, 2);
    assert_eq!(report.awaiting_tail_promoted_to_queued, 1);

    let index = StoreIndex::open(&db_path).unwrap();
    assert_eq!(
        index.get_export(exp_no_snapshot_id).unwrap().unwrap().state,
        ExportDbState::Failed,
        "SaveLast sem snapshot de cauda deve falhar explicitamente (jamais truncar silenciosamente)"
    );
    assert_eq!(
        index
            .get_export(exp_corrupt_snapshot_id)
            .unwrap()
            .unwrap()
            .state,
        ExportDbState::Failed,
        "SaveLast com snapshot de cauda corrompido deve falhar explicitamente"
    );
    assert!(!corrupt_tail_abs.exists());

    assert_eq!(
        index
            .get_export(exp_valid_snapshot_id)
            .unwrap()
            .unwrap()
            .state,
        ExportDbState::Queued,
        "SaveLast com cauda íntegra validada por UUID/SHA-256 pode avançar para queued"
    );
    assert!(valid_tail_abs.exists());

    // Apenas o job promovido a `queued` mantém pin; zero pins terminais.
    assert_eq!(
        index.list_active_pins().unwrap(),
        vec![(exp_valid_snapshot_id, seg1_id)]
    );
    assert_eq!(index.count_terminal_pins().unwrap(), 0);
}

#[test]
fn remuxing_interrupted_reconciliation_and_orphan_pin_cleanup() {
    let tmp = TempTestDir::new("remux-and-pins");
    let db_path = tmp.path().join("index.sqlite");
    let export_root = tmp.path().join("Exports");
    fs::create_dir_all(&export_root).unwrap();

    let managed_root = ManagedBufferRoot::initialize(tmp.path(), Some("buf-rec-remux"))
        .expect("inicializar buffer");
    let writer = SegmentWriter::new();
    let t0_utc = 1_700_000_000_000i64;
    let clock = FakeClock::new_10mhz(t0_utc);

    let clip_ok_path = export_root.join("clip_remux_ok.mp4");
    let clip_fail_path = export_root.join("clip_remux_fail.mp4");
    let clip_done_path = export_root.join("clip_done.mp4");

    let (seg1, seg2, exp_requeue_id, exp_fail_id, exp_done_id) = {
        let mut index = StoreIndex::open(&db_path).unwrap();
        let (sid, cfg_hash) = setup_session(
            &mut index,
            &managed_root,
            &writer,
            &clock,
            "c:\\games\\sim.exe",
            "Sim",
        );
        let s1 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            1,
            0,
            2_000,
            t0_utc,
            cfg_hash,
            false,
        );
        let s2 = publish_segment(
            &mut index,
            &managed_root,
            &writer,
            sid,
            2,
            2_000,
            2_000,
            t0_utc,
            cfg_hash,
            false,
        );

        // Job R1 em `remuxing` com segmento íntegro -> deve voltar para `queued` e limpar `.part`.
        let p_ok = index
            .create_export_plan(&CreateExportPlanParams {
                request_key: "req-remux-ok".to_string(),
                plan_id: "plan-remux-ok".to_string(),
                session_id: sid,
                game_name: "Sim".to_string(),
                in_ms: 0,
                out_ms: 2_000,
                actual_in_ms: Some(0),
                actual_out_ms: Some(2_000),
                mode: ExportMode::Mixed,
                local_path: clip_ok_path.to_string_lossy().to_string(),
                created_utc_ms: t0_utc,
                expires_utc_ms: t0_utc + 60_000,
                segment_ids: vec![s1.segment_id],
            })
            .unwrap();
        index
            .confirm_export_plan("plan-remux-ok", "req-remux-ok", t0_utc + 1_000)
            .unwrap();
        index
            .transition_export_state(p_ok.export_id, ExportDbState::Remuxing, t0_utc + 2_000, None)
            .unwrap();

        // Job R2 em `remuxing` cujo segmento pinado (s2) será corrompido -> deve falhar explicitamente.
        let p_fail = index
            .create_export_plan(&CreateExportPlanParams {
                request_key: "req-remux-fail".to_string(),
                plan_id: "plan-remux-fail".to_string(),
                session_id: sid,
                game_name: "Sim".to_string(),
                in_ms: 2_000,
                out_ms: 4_000,
                actual_in_ms: Some(2_000),
                actual_out_ms: Some(4_000),
                mode: ExportMode::Mixed,
                local_path: clip_fail_path.to_string_lossy().to_string(),
                created_utc_ms: t0_utc,
                expires_utc_ms: t0_utc + 60_000,
                segment_ids: vec![s2.segment_id],
            })
            .unwrap();
        index
            .confirm_export_plan("plan-remux-fail", "req-remux-fail", t0_utc + 1_000)
            .unwrap();
        index
            .transition_export_state(
                p_fail.export_id,
                ExportDbState::Remuxing,
                t0_utc + 2_000,
                None,
            )
            .unwrap();

        // Job terminal `local_ready` para simular um pin órfão injetado antes da recuperação.
        let p_done = index
            .create_export_plan(&CreateExportPlanParams {
                request_key: "req-done".to_string(),
                plan_id: "plan-done".to_string(),
                session_id: sid,
                game_name: "Sim".to_string(),
                in_ms: 0,
                out_ms: 2_000,
                actual_in_ms: Some(0),
                actual_out_ms: Some(2_000),
                mode: ExportMode::Mixed,
                local_path: clip_done_path.to_string_lossy().to_string(),
                created_utc_ms: t0_utc,
                expires_utc_ms: t0_utc + 60_000,
                segment_ids: vec![s1.segment_id],
            })
            .unwrap();
        index
            .confirm_export_plan("plan-done", "req-done", t0_utc + 1_000)
            .unwrap();
        index
            .transition_export_state(
                p_done.export_id,
                ExportDbState::LocalReady,
                t0_utc + 3_000,
                None,
            )
            .unwrap();

        (s1, s2, p_ok.export_id, p_fail.export_id, p_done.export_id)
    };

    // Parciais de remux interrompido no diretório de exportação.
    let partial_ok = PathBuf::from(format!("{}.part", clip_ok_path.display()));
    fs::write(&partial_ok, b"remux parcial").unwrap();

    // Corrompe s2 no disco.
    fs::write(&seg2.abs_path, b"corrompido").unwrap();

    // Injeta propositalmente um pin órfão em um job terminal para testar a limpeza defensiva.
    {
        let raw = Connection::open(&db_path).unwrap();
        raw.execute_batch("DROP TRIGGER validate_pin;").unwrap();
        raw.execute(
            "INSERT INTO export_segments (export_id, segment_id) VALUES (?1, ?2)",
            params![exp_done_id, seg1.segment_id],
        )
        .unwrap();
        raw.execute_batch(
            "CREATE TRIGGER validate_pin BEFORE INSERT ON export_segments
             WHEN NOT EXISTS (
               SELECT 1 FROM exports e JOIN segments s ON e.session_id = s.session_id
               WHERE e.export_id = NEW.export_id AND s.segment_id = NEW.segment_id
                 AND e.state IN ('planning','awaiting_tail','queued','remuxing') AND s.state = 'ready'
             )
             BEGIN
               SELECT RAISE(ABORT, 'invalid pin');
             END;",
        )
        .unwrap();
    }

    let before_idx = StoreIndex::open(&db_path).unwrap();
    assert_eq!(before_idx.count_terminal_pins().unwrap(), 1);
    drop(before_idx);

    let report = recover_store(
        &db_path,
        &managed_root,
        &RecoveryOptions::new(t0_utc + 30_000).with_export_root(export_root),
    )
    .expect("recuperação de remuxing e pins órfãos");

    assert_eq!(report.remuxing_requeued, 1);
    assert_eq!(report.remuxing_failed, 1);
    assert_eq!(report.orphan_pins_removed, 1);
    assert!(!partial_ok.exists());

    let index = StoreIndex::open(&db_path).unwrap();
    assert_eq!(
        index.get_export(exp_requeue_id).unwrap().unwrap().state,
        ExportDbState::Queued
    );
    assert_eq!(
        index.get_export(exp_fail_id).unwrap().unwrap().state,
        ExportDbState::Failed
    );
    assert_eq!(index.count_terminal_pins().unwrap(), 0);
    assert_eq!(
        index.list_active_pins().unwrap(),
        vec![(exp_requeue_id, seg1.segment_id)]
    );
}

#[test]
fn legacy_buffer_survives_restart_crash_and_empty_session() {
    use izanagi_core::{Command, CommandReply, EngineOptions, IzanagiEngine, NoopEventSink};
    use izanagi_core::engine::AppConfig;
    use std::{sync::Arc, time::Duration};

    let tmp = TempTestDir::new("legacy-restart");
    let mut config = AppConfig::default();
    config.buffer_root = tmp.path().join("custom");
    config.export_root = tmp.path().join("clips");
    let file = tmp.path().join("config.json");
    config.save_atomic(&file).unwrap();
    let root = ManagedBufferRoot::initialize(&config.buffer_root, None).unwrap();
    let path = root.dir().join("index.sqlite");
    let clock = FakeClock::new_10mhz(1_700_000_000_000);
    let now = clock.now_utc_ms();
    let writer = SegmentWriter::new();
    Connection::open(&path).unwrap().execute_batch(
        &izanagi_core::store::MIGRATION_001_SQL.replace(
            "display_name TEXT NOT NULL,", "display_name TEXT NOT NULL DEFAULT '',"
        )
    ).unwrap();
    let mut idx = StoreIndex::open(&path).unwrap();
    let (first, hash) = setup_session(&mut idx, &root, &writer, &clock, "a.exe", "A");
    publish_segment(&mut idx, &root, &writer, first, 1, 0, 5000, now, hash, true);
    idx.update_session_state(first, SessionDbState::Closed, Some(now+5000), Some("normal")).unwrap();
    let (second, hash) = setup_session(&mut idx, &root, &writer, &clock, "b.exe", "B");
    publish_segment(&mut idx, &root, &writer, second, 1, 0, 2000, now+6000, hash, true);
    drop(idx);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("ALTER TABLE games RENAME COLUMN display_name TO legacy_name;
                            PRAGMA user_version=1;").unwrap();
        conn.execute("INSERT INTO exports(request_key,session_id,game_name,in_ms,out_ms,mode,local_path,state,created_utc_ms,updated_utc_ms)
                      VALUES ('legacy',?1,'A',0,5000,'mixed','old.mp4','local_ready',1,2)", [first]).unwrap();
    }
    let start = || IzanagiEngine::start(EngineOptions {
        home_dir: Some(tmp.path().to_owned()), config_path: Some(file.clone()),
        ..Default::default()
    }, Arc::new(NoopEventSink)).unwrap();
    let engine = start();
    let mut idx = StoreIndex::open(&path).unwrap();
    assert_eq!(idx.user_version().unwrap(), 2);
    assert_eq!(idx.get_session(second).unwrap().unwrap().state, SessionDbState::Interrupted);
    assert_eq!(idx.ready_segments_summary().unwrap().0, 2);
    let thumb = idx.list_thumbnails_in_range(first, 0, 5000, None, 10).unwrap().0.remove(0);
    assert_eq!((thumb.width, thumb.height), (160, 90));
    assert!(root.resolve_safe_rel_path(&thumb.rel_path).unwrap().is_file());
    let (empty, _) = setup_session(&mut idx, &root, &writer, &clock, "empty.exe", "Empty");
    assert_eq!(idx.query_timeline_page(0, i64::MAX, None, 10).unwrap().items.len(), 2);
    let reply = engine.handle().call(Command::SaveLast { seconds: 30, upload: false }, Duration::from_secs(5)).unwrap();
    assert!(matches!(reply, CommandReply::SaveLastAccepted { .. }));
    let job = idx.get_export(idx.next_queued_export_id().unwrap().unwrap()).unwrap().unwrap();
    assert_eq!((job.session_id, job.out_ms), (Some(second), 2000));
    let _ = engine.shutdown();
    drop(idx);
    let engine = start();
    let idx = StoreIndex::open(&path).unwrap();
    assert!(idx.get_session(empty).unwrap().is_none());
    assert_eq!(idx.count_exports().unwrap(), 2);
    assert_eq!(idx.find_export_by_request_key("legacy").unwrap().unwrap().state, ExportDbState::LocalReady);
    assert_eq!(idx.list_ready_segments_for_session(first).unwrap()[0].end_ms, 5000);
    assert_eq!(engine.handle().snapshot().unwrap().ready_segments_count, 2);
    let _ = engine.shutdown();
}
