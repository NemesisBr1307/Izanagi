use izanagi_core::engine::actor::BreakReason;
use izanagi_core::engine::config::{AppConfig, ConfigPatch};
use izanagi_core::media::projection::inspect_projected_fragment;
use izanagi_core::media::{
    build_fragment_m4s, build_init_segment, build_synthetic_fragment_tracks,
    inspect_projected_init, sha256_bytes, AudioTrimMap, FragmentMetadataInput, InitSegmentConfig,
    TrackAudioTrim, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use izanagi_core::store::index::{
    NewSessionParams, NewThumbnailParams, PrepareSegmentParams, ReserveSegmentParams, StoreIndex,
};
use izanagi_core::store::{FakeVolumeSpaceProvider, ManagedBufferRoot};
use izanagi_core::{Command, CommandReply, EngineOptions, IzanagiEngine, NoopEventSink};
use izanagi_app_lib::commands::build_playback_manifest;
use izanagi_app_lib::media::{
    MediaHttpRequest, MediaReadPool, DEV_WEBVIEW_ORIGIN, PROD_WEBVIEW_ORIGIN,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_dir(tag: &str) -> PathBuf {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "izanagi-lote2-proto-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("criar dir temporário");
    dir
}

fn make_req(method: &str, uri: &str, origin: Option<&str>) -> MediaHttpRequest {
    MediaHttpRequest {
        webview_label: "main".to_string(),
        method: method.to_string(),
        uri: uri.to_string(),
        origin: origin.map(str::to_string),
        access_control_request_method: None,
        access_control_request_headers: None,
    }
}

fn sha256_hex_test(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn start_test_engine(root_dir: &Path) -> (IzanagiEngine, PathBuf, ManagedBufferRoot) {
    let buffer_parent = root_dir.join("Buffer");
    let export_root = root_dir.join("Clips");
    fs::create_dir_all(&buffer_parent).unwrap();
    fs::create_dir_all(&export_root).unwrap();

    let managed = ManagedBufferRoot::initialize(&buffer_parent, None).expect("init buffer root");
    let db_path = managed.dir().join("index.sqlite");

    let mut cfg = AppConfig::default();
    cfg.buffer_root = buffer_parent;
    cfg.export_root = export_root;

    let mut opts = EngineOptions::default();
    opts.home_dir = Some(root_dir.to_path_buf());
    opts.config_path = Some(root_dir.join("config.json"));
    opts.db_path = Some(db_path.clone());
    opts.managed_root = Some(managed.clone());
    opts.initial_config = Some(cfg);
    opts.volume_provider = Some(Arc::new(FakeVolumeSpaceProvider::new(100_000_000_000)));

    let engine = IzanagiEngine::start(opts, Arc::new(NoopEventSink)).expect("start engine");
    (engine, db_path, managed)
}

#[test]
fn origin_host_method_and_preflight_validation_are_strict() {
    let tmp = unique_dir("cors-preflight");
    let (engine, _db, _root) = start_test_engine(&tmp);
    let read_hits = Arc::new(AtomicUsize::new(0));
    let read_hits_hook = Arc::clone(&read_hits);

    let prod_pool = MediaReadPool::start_with_options(
        engine.handle().media_reader(),
        false,
        Some(Arc::new(move |_| {
            read_hits_hook.fetch_add(1, Ordering::Relaxed);
        })),
    )
    .expect("start prod pool");

    // 1. Origem ausente -> 403 sem Access-Control-Allow-Origin.
    let resp = prod_pool.handle_blocking(make_req(
        "GET",
        "http://izanagi-media.localhost/v1/0/1/video/init.mp4",
        None,
    ));
    assert_eq!(resp.status, 403);
    assert!(resp.header("Access-Control-Allow-Origin").is_none());

    // 2. Origem "null" ou externa -> 403.
    for bad_origin in ["null", "https://evil.example", "http://tauri.localhost/"] {
        let resp = prod_pool.handle_blocking(make_req(
            "GET",
            "http://izanagi-media.localhost/v1/0/1/video/init.mp4",
            Some(bad_origin),
        ));
        assert_eq!(resp.status, 403, "origem {bad_origin} deveria falhar");
        assert!(resp.header("Access-Control-Allow-Origin").is_none());
    }

    // 3. Origem de dev bloqueada quando allow_dev_origin=false (produção).
    let dev_blocked = prod_pool.handle_blocking(make_req(
        "GET",
        "http://izanagi-media.localhost/v1/0/1/video/init.mp4",
        Some(DEV_WEBVIEW_ORIGIN),
    ));
    assert_eq!(dev_blocked.status, 403);

    // 4. WebView diferente de "main" -> 403.
    let mut foreign_webview = make_req(
        "GET",
        "http://izanagi-media.localhost/v1/0/1/video/init.mp4",
        Some(PROD_WEBVIEW_ORIGIN),
    );
    foreign_webview.webview_label = "popup".to_string();
    assert_eq!(prod_pool.handle_blocking(foreign_webview).status, 403);

    // 5. Host externo ou esquema indevido -> 403.
    assert_eq!(
        prod_pool
            .handle_blocking(make_req(
                "GET",
                "http://evil.localhost/v1/0/1/video/init.mp4",
                Some(PROD_WEBVIEW_ORIGIN),
            ))
            .status,
        403
    );

    // 6. Métodos fora de GET/OPTIONS -> 405.
    assert_eq!(
        prod_pool
            .handle_blocking(make_req(
                "POST",
                "http://izanagi-media.localhost/v1/0/1/video/init.mp4",
                Some(PROD_WEBVIEW_ORIGIN),
            ))
            .status,
        405
    );

    // 7. Preflight OPTIONS válido -> 204 imediato sem tocar SQLite/mídia.
    let mut preflight_ok = make_req(
        "OPTIONS",
        "http://izanagi-media.localhost/v1/999/888/video/777.m4s",
        Some(PROD_WEBVIEW_ORIGIN),
    );
    preflight_ok.access_control_request_method = Some("GET".to_string());
    preflight_ok.access_control_request_headers = Some("Accept, Content-Type".to_string());
    let pf_resp = prod_pool.handle_blocking(preflight_ok);
    assert_eq!(pf_resp.status, 204);
    assert!(pf_resp.body.is_empty());
    assert_eq!(
        pf_resp.header("Access-Control-Allow-Origin"),
        Some(PROD_WEBVIEW_ORIGIN)
    );
    assert_ne!(pf_resp.header("Access-Control-Allow-Origin"), Some("*"));
    assert!(pf_resp.header("Access-Control-Allow-Credentials").is_none());
    assert_eq!(
        pf_resp.header("Access-Control-Allow-Methods"),
        Some("GET, OPTIONS")
    );
    assert_eq!(
        pf_resp.header("Access-Control-Allow-Headers"),
        Some("Accept, Content-Type")
    );
    assert_eq!(
        pf_resp.header("Vary"),
        Some("Origin, Access-Control-Request-Method, Access-Control-Request-Headers")
    );
    assert_eq!(
        read_hits.load(Ordering::Relaxed),
        0,
        "preflight OPTIONS não pode abrir mídia/SQLite"
    );

    // 8. Preflight com método ou header fora do permitido -> 403.
    let mut pf_bad_method = make_req(
        "OPTIONS",
        "http://izanagi-media.localhost/v1/0/1/video/init.mp4",
        Some(PROD_WEBVIEW_ORIGIN),
    );
    pf_bad_method.access_control_request_method = Some("DELETE".to_string());
    assert_eq!(prod_pool.handle_blocking(pf_bad_method).status, 403);

    let mut pf_bad_hdr = make_req(
        "OPTIONS",
        "http://izanagi-media.localhost/v1/0/1/video/init.mp4",
        Some(PROD_WEBVIEW_ORIGIN),
    );
    pf_bad_hdr.access_control_request_method = Some("GET".to_string());
    pf_bad_hdr.access_control_request_headers = Some("X-Forbidden".to_string());
    assert_eq!(prod_pool.handle_blocking(pf_bad_hdr).status, 403);

    prod_pool.shutdown();
    let _ = engine.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn traversal_double_encoding_and_malformed_ids_return_400_without_path_leak() {
    let tmp = unique_dir("traversal");
    let (engine, _db, root) = start_test_engine(&tmp);
    let pool = MediaReadPool::start_with_options(engine.handle().media_reader(), false, None)
        .expect("start pool");

    let bad_uris = [
        "http://izanagi-media.localhost/v1/0/1/video/../../secret.m4s",
        "http://izanagi-media.localhost/v1/0/1/video/%2e%2e/1.m4s",
        "http://izanagi-media.localhost/v1/0/1/video/%252e%252e/1.m4s",
        "http://izanagi-media.localhost/v1/0/1/video/1%2f2.m4s",
        "http://izanagi-media.localhost/v1/0/1/video\\1.m4s",
        "http://izanagi-media.localhost/v1/0/1/video//1.m4s",
        "http://izanagi-media.localhost/v1/0/1/video/1.m4s?token=1",
        "http://izanagi-media.localhost/v1/0/0/video/init.mp4",
        "http://izanagi-media.localhost/v1/0/-1/video/init.mp4",
        "http://izanagi-media.localhost/v1/0/+1/video/init.mp4",
        "http://izanagi-media.localhost/v1/0/abc/video/init.mp4",
        "http://izanagi-media.localhost/v2/0/1/video/init.mp4",
    ];

    for uri in bad_uris {
        let resp = pool.handle_blocking(make_req("GET", uri, Some(PROD_WEBVIEW_ORIGIN)));
        assert_eq!(resp.status, 400, "URI `{uri}` deveria retornar 400");
        let body_text = String::from_utf8_lossy(&resp.body);
        assert!(
            !body_text.contains(&root.dir_string()),
            "erro não pode vazar caminho do buffer"
        );
    }

    pool.shutdown();
    let _ = engine.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn serves_projected_media_thumbs_missing_mix_204_non_ready_truncated_and_fifo_race_410() {
    let tmp = unique_dir("e2e-media");
    let (engine, db_path, root) = start_test_engine(&tmp);

    let init_cfg = InitSegmentConfig::synthetic(1920, 1080);
    let config_hash_bytes = init_cfg.compute_config_hash_bytes();
    let config_hash_hex = init_cfg.compute_config_hash_hex();
    let five_track_init = build_init_segment(&init_cfg).expect("build init.mp4");

    let mut index = StoreIndex::open(&db_path).expect("open rw index");
    let game = index
        .upsert_game("c:\\games\\cyber.exe", "Cyber Test")
        .expect("upsert game");

    let init_rel = "sessions/s1/init.mp4";
    let init_abs = root.resolve_safe_rel_path(init_rel).unwrap();
    fs::create_dir_all(init_abs.parent().unwrap()).unwrap();
    fs::write(&init_abs, &five_track_init).unwrap();

    let session = index
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: root.dir_string(),
            init_path: init_rel.to_string(),
            init_bytes: five_track_init.len() as u64,
            started_utc_ms: 1_750_000_000_000,
            qpc_origin: 1000,
            qpc_frequency: 10_000_000,
            width: 1920,
            height: 1080,
            config_hash: config_hash_hex,
        })
        .expect("create session");

    // 1) Segmento completo (5 trilhas, com Mix + miniatura JPEG).
    let tracks_full = build_synthetic_fragment_tracks(900_000, 480_000, 5_000, 100);
    let built_full = build_fragment_m4s(
        &tracks_full,
        &FragmentMetadataInput {
            session_id: session.session_id as u64,
            seq: 1,
            run_no: 1,
            start_ms: 0,
            end_ms: 5_000,
            start_utc_ms: 1_750_000_000_000,
            end_utc_ms: 1_750_000_005_000,
            break_reason: BreakReason::Initial,
            source_mask: 7,
            audio_trims: AudioTrimMap {
                mix: TrackAudioTrim {
                    start_samples: 1024,
                    end_samples: 0,
                },
                ..Default::default()
            },
            config_hash_sha256: config_hash_bytes,
        },
    )
    .expect("build seg 1");
    let seg1_rel = "sessions/s1/seg_000001.m4s";
    fs::write(root.resolve_safe_rel_path(seg1_rel).unwrap(), &built_full.bytes).unwrap();
    let thumb_rel = "sessions/s1/thumb_1.jpg";
    let jpeg_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0xFF, 0xD9];
    fs::write(root.resolve_safe_rel_path(thumb_rel).unwrap(), &jpeg_bytes).unwrap();

    let seg1_id = index
        .reserve_segment_writing(&ReserveSegmentParams {
            session_id: session.session_id,
            seq: 1,
            run_no: 1,
            break_reason: BreakReason::Initial,
            provisional_start_ms: 0,
            provisional_end_ms: 5_000,
            provisional_start_utc_ms: 1_750_000_000_000,
            provisional_end_utc_ms: 1_750_000_005_000,
            rel_path: seg1_rel.to_string(),
            source_mask: 7,
        })
        .unwrap();
    index
        .prepare_segment(&PrepareSegmentParams {
            segment_id: seg1_id,
            start_ms: 0,
            end_ms: 5_000,
            start_utc_ms: 1_750_000_000_000,
            end_utc_ms: 1_750_000_005_000,
            size_bytes: built_full.bytes.len() as u64,
            checksum: built_full.file_sha256_hex.clone(),
            source_mask: 7,
            audio_trims: AudioTrimMap {
                mix: TrackAudioTrim {
                    start_samples: 1024,
                    end_samples: 0,
                },
                ..Default::default()
            },
        })
        .unwrap();
    index
        .commit_segment_ready(
            seg1_id,
            &[NewThumbnailParams {
                timestamp_ms: 1_000,
                rel_path: thumb_rel.to_string(),
                size_bytes: jpeg_bytes.len() as u64,
                width: 160,
                height: 90,
            }],
            &[],
        )
        .unwrap();
    let (thumbs, _, _) = index
        .list_thumbnails_in_range(session.session_id, 0, 10_000, None, 10)
        .unwrap();
    let thumb_id = thumbs[0].thumbnail_id;

    // 2) Segmento sem trilha Mix (ID 5 ausente -> 204 No Content).
    let tracks_no_mix: Vec<_> = build_synthetic_fragment_tracks(1_350_000, 720_000, 5_000, 200)
        .into_iter()
        .filter(|t| t.track_id != TRACK_ID_MIX_AUDIO)
        .collect();
    let built_no_mix = build_fragment_m4s(
        &tracks_no_mix,
        &FragmentMetadataInput {
            session_id: session.session_id as u64,
            seq: 2,
            run_no: 1,
            start_ms: 5_000,
            end_ms: 10_000,
            start_utc_ms: 1_750_000_005_000,
            end_utc_ms: 1_750_000_010_000,
            break_reason: BreakReason::Initial,
            source_mask: 0,
            audio_trims: AudioTrimMap::default(),
            config_hash_sha256: config_hash_bytes,
        },
    )
    .expect("build seg 2 sem Mix");
    let seg2_rel = "sessions/s1/seg_000002.m4s";
    fs::write(root.resolve_safe_rel_path(seg2_rel).unwrap(), &built_no_mix.bytes).unwrap();
    let seg2_id = index
        .reserve_segment_writing(&ReserveSegmentParams {
            session_id: session.session_id,
            seq: 2,
            run_no: 1,
            break_reason: BreakReason::Initial,
            provisional_start_ms: 5_000,
            provisional_end_ms: 10_000,
            provisional_start_utc_ms: 1_750_000_005_000,
            provisional_end_utc_ms: 1_750_000_010_000,
            rel_path: seg2_rel.to_string(),
            source_mask: 0,
        })
        .unwrap();
    index
        .prepare_segment(&PrepareSegmentParams {
            segment_id: seg2_id,
            start_ms: 5_000,
            end_ms: 10_000,
            start_utc_ms: 1_750_000_005_000,
            end_utc_ms: 1_750_000_010_000,
            size_bytes: built_no_mix.bytes.len() as u64,
            checksum: built_no_mix.file_sha256_hex.clone(),
            source_mask: 0,
            audio_trims: AudioTrimMap::default(),
        })
        .unwrap();
    index.commit_segment_ready(seg2_id, &[], &[]).unwrap();

    // 3) Segmento com caixa truncada em disco -> 422.
    let truncated_bytes = built_full.bytes[..64].to_vec();
    let seg3_rel = "sessions/s1/seg_000003.m4s";
    fs::write(root.resolve_safe_rel_path(seg3_rel).unwrap(), &truncated_bytes).unwrap();
    let seg3_id = index
        .reserve_segment_writing(&ReserveSegmentParams {
            session_id: session.session_id,
            seq: 3,
            run_no: 2,
            break_reason: BreakReason::Focus,
            provisional_start_ms: 10_000,
            provisional_end_ms: 15_000,
            provisional_start_utc_ms: 1_750_000_010_000,
            provisional_end_utc_ms: 1_750_000_015_000,
            rel_path: seg3_rel.to_string(),
            source_mask: 7,
        })
        .unwrap();
    index
        .prepare_segment(&PrepareSegmentParams {
            segment_id: seg3_id,
            start_ms: 10_000,
            end_ms: 15_000,
            start_utc_ms: 1_750_000_010_000,
            end_utc_ms: 1_750_000_015_000,
            size_bytes: truncated_bytes.len() as u64,
            checksum: sha256_hex_test(&truncated_bytes),
            source_mask: 7,
            audio_trims: AudioTrimMap {
                mix: TrackAudioTrim {
                    start_samples: 2048,
                    end_samples: 0,
                },
                ..Default::default()
            },
        })
        .unwrap();
    index.commit_segment_ready(seg3_id, &[], &[]).unwrap();

    // 4) Segmento ainda em `writing` -> 404.
    let seg4_rel = "sessions/s1/seg_000004.m4s";
    let seg4_id = index
        .reserve_segment_writing(&ReserveSegmentParams {
            session_id: session.session_id,
            seq: 4,
            run_no: 2,
            break_reason: BreakReason::Initial,
            provisional_start_ms: 15_000,
            provisional_end_ms: 20_000,
            provisional_start_utc_ms: 1_750_000_015_000,
            provisional_end_utc_ms: 1_750_000_020_000,
            rel_path: seg4_rel.to_string(),
            source_mask: 7,
        })
        .unwrap();

    let pool = MediaReadPool::start_with_options(engine.handle().media_reader(), false, None)
        .expect("start pool");

    // IDs inexistentes -> 404.
    assert_eq!(
        pool.handle_blocking(make_req(
            "GET",
            &format!("http://izanagi-media.localhost/v1/0/999999/video/init.mp4"),
            Some(PROD_WEBVIEW_ORIGIN),
        ))
        .status,
        404
    );
    assert_eq!(
        pool.handle_blocking(make_req(
            "GET",
            &format!("http://izanagi-media.localhost/v1/0/{}/video/999999.m4s", session.session_id),
            Some(PROD_WEBVIEW_ORIGIN),
        ))
        .status,
        404
    );

    // Init vídeo e init áudio (1 trilha cada + MIME + CORS).
    let v_init = pool.handle_blocking(make_req(
        "GET",
        &format!("http://izanagi-media.localhost/v1/0/{}/video/init.mp4", session.session_id),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(v_init.status, 200);
    assert_eq!(v_init.header("Content-Type"), Some("video/mp4"));
    assert_eq!(
        v_init.header("Access-Control-Allow-Origin"),
        Some(PROD_WEBVIEW_ORIGIN)
    );
    assert_eq!(v_init.header("Cache-Control"), Some("no-store"));
    assert_eq!(v_init.header("X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(v_init.header("Vary"), Some("Origin"));
    let v_init_sum = inspect_projected_init(&v_init.body).unwrap();
    assert_eq!(v_init_sum.trak_ids, vec![TRACK_ID_VIDEO]);
    assert_eq!(v_init_sum.video_codec.as_deref(), Some("avc1.4D4028"));

    let a_init = pool.handle_blocking(make_req(
        "GET",
        &format!("http://izanagi-media.localhost/v1/0/{}/audio/init.mp4", session.session_id),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(a_init.status, 200);
    assert_eq!(a_init.header("Content-Type"), Some("audio/mp4"));
    let a_init_sum = inspect_projected_init(&a_init.body).unwrap();
    assert_eq!(a_init_sum.trak_ids, vec![TRACK_ID_MIX_AUDIO]);
    assert_eq!(a_init_sum.audio_codec.as_deref(), Some("mp4a.40.2"));

    // Fragmento vídeo projetado: sem `uuid`, tfdt preservado e hash exato de cada amostra.
    let v_seg = pool.handle_blocking(make_req(
        "GET",
        &format!(
            "http://izanagi-media.localhost/v1/0/{}/video/{}.m4s",
            session.session_id, seg1_id
        ),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(v_seg.status, 200);
    assert_eq!(v_seg.header("Content-Type"), Some("video/mp4"));
    let v_sum = inspect_projected_fragment(&v_seg.body).unwrap();
    assert!(!v_sum.has_uuid_box);
    assert_eq!(v_sum.track_id, TRACK_ID_VIDEO);
    assert_eq!(v_sum.tfdt, 900_000);
    let orig_video = tracks_full
        .iter()
        .find(|t| t.track_id == TRACK_ID_VIDEO)
        .unwrap();
    assert_eq!(v_sum.samples.len(), orig_video.samples.len());
    for (p, o) in v_sum.samples.iter().zip(orig_video.samples.iter()) {
        assert_eq!(
            sha256_bytes(&v_seg.body[p.offset_in_fragment..p.offset_in_fragment + p.size]),
            sha256_bytes(&o.data)
        );
    }

    // Fragmento áudio Mix projetado: sem `uuid`, tfdt preservado e hash exato de cada amostra.
    let a_seg = pool.handle_blocking(make_req(
        "GET",
        &format!(
            "http://izanagi-media.localhost/v1/0/{}/audio/{}.m4s",
            session.session_id, seg1_id
        ),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(a_seg.status, 200);
    assert_eq!(a_seg.header("Content-Type"), Some("audio/mp4"));
    let a_sum = inspect_projected_fragment(&a_seg.body).unwrap();
    assert!(!a_sum.has_uuid_box);
    assert_eq!(a_sum.track_id, TRACK_ID_MIX_AUDIO);
    assert_eq!(a_sum.tfdt, 480_000);
    let orig_mix = tracks_full
        .iter()
        .find(|t| t.track_id == TRACK_ID_MIX_AUDIO)
        .unwrap();
    assert_eq!(a_sum.samples.len(), orig_mix.samples.len());
    for (p, o) in a_sum.samples.iter().zip(orig_mix.samples.iter()) {
        assert_eq!(
            sha256_bytes(&a_seg.body[p.offset_in_fragment..p.offset_in_fragment + p.size]),
            sha256_bytes(&o.data)
        );
    }

    // Segmento sem Mix -> 204 No Content com corpo vazio.
    let no_mix_resp = pool.handle_blocking(make_req(
        "GET",
        &format!(
            "http://izanagi-media.localhost/v1/0/{}/audio/{}.m4s",
            session.session_id, seg2_id
        ),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(no_mix_resp.status, 204);
    assert!(no_mix_resp.body.is_empty());
    assert_eq!(no_mix_resp.header("Content-Length"), Some("0"));

    // Miniatura JPEG.
    let thumb_resp = pool.handle_blocking(make_req(
        "GET",
        &format!(
            "http://izanagi-media.localhost/v1/0/{}/thumbs/{}.jpg",
            session.session_id, thumb_id
        ),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(thumb_resp.status, 200);
    assert_eq!(thumb_resp.header("Content-Type"), Some("image/jpeg"));
    assert_eq!(thumb_resp.body, jpeg_bytes);

    // Segmento `writing` -> 404; segmento truncado -> 422.
    assert_eq!(
        pool.handle_blocking(make_req(
            "GET",
            &format!(
                "http://izanagi-media.localhost/v1/0/{}/video/{}.m4s",
                session.session_id, seg4_id
            ),
            Some(PROD_WEBVIEW_ORIGIN),
        ))
        .status,
        404
    );
    assert_eq!(
        pool.handle_blocking(make_req(
            "GET",
            &format!(
                "http://izanagi-media.localhost/v1/0/{}/video/{}.m4s",
                session.session_id, seg3_id
            ),
            Some(PROD_WEBVIEW_ORIGIN),
        ))
        .status,
        422
    );

    // Manifesto paginado de reprodução: codecs reais, priming consolidado por run e sem caminhos absolutos.
    let manifest_p1 = build_playback_manifest(
        &engine.handle().media_reader(),
        session.session_id,
        None,
        2,
        256 * 1024,
    )
    .expect("build manifest page 1");
    assert_eq!(manifest_p1.video_codec, "avc1.4D4028");
    assert_eq!(manifest_p1.audio_codec, "mp4a.40.2");
    assert_eq!(manifest_p1.segments.len(), 2);
    assert!(manifest_p1.has_more);
    assert_eq!(manifest_p1.next_after_seq, Some(2));
    // Run 1 consolidou priming=1024 do seg1 sem sobrescrever com 0 do seg2; Run 2 tem 2048.
    assert_eq!(manifest_p1.runs.len(), 2);
    assert_eq!(manifest_p1.runs[0].run_no, 1);
    assert_eq!(manifest_p1.runs[0].priming_samples, 1024);
    assert_eq!(manifest_p1.runs[1].run_no, 2);
    assert_eq!(manifest_p1.runs[1].priming_samples, 2048);
    let manifest_json = serde_json::to_string(&manifest_p1).unwrap();
    assert!(
        !manifest_json.contains(&root.dir_string()),
        "manifesto não pode expor caminho absoluto do buffer"
    );

    let manifest_p2 = build_playback_manifest(
        &engine.handle().media_reader(),
        session.session_id,
        manifest_p1.next_after_seq,
        2,
        256 * 1024,
    )
    .expect("build manifest page 2");
    assert_eq!(manifest_p2.segments.len(), 1);
    assert_eq!(manifest_p2.segments[0].seq, 3);
    assert!(!manifest_p2.has_more);

    pool.shutdown();

    // 5) Corrida de FIFO determinística: hook transita seg1 para `deleting` entre consulta e leitura -> 410.
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = Arc::clone(&fired);
    let db_for_hook = db_path.clone();
    let fifo_pool = MediaReadPool::start_with_options(
        engine.handle().media_reader(),
        false,
        Some(Arc::new(move |_| {
            if !fired_clone.swap(true, Ordering::AcqRel) {
                let mut rw = StoreIndex::open(&db_for_hook).expect("open rw in hook");
                let del = rw
                    .select_and_mark_deleting_oldest(&[], None)
                    .expect("mark oldest deleting");
                assert!(del.is_some());
            }
        })),
    )
    .expect("start fifo pool");

    let race_resp = fifo_pool.handle_blocking(make_req(
        "GET",
        &format!(
            "http://izanagi-media.localhost/v1/0/{}/video/{}.m4s",
            session.session_id, seg1_id
        ),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(race_resp.status, 410);

    // Após já estar em `deleting`, acesso subsequente também devolve 410.
    let deleting_resp = fifo_pool.handle_blocking(make_req(
        "GET",
        &format!(
            "http://izanagi-media.localhost/v1/0/{}/video/{}.m4s",
            session.session_id, seg1_id
        ),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(deleting_resp.status, 410);

    fifo_pool.shutdown();
    let _ = engine.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn buffer_root_swap_invalidates_old_generation_with_410_and_reopens_pool_on_new_generation() {
    let tmp = unique_dir("gen-swap");
    let (engine, _db, _root) = start_test_engine(&tmp);
    let pool = MediaReadPool::start_with_options(engine.handle().media_reader(), false, None)
        .expect("start pool");

    let new_buffer_parent = tmp.join("BufferNew");
    fs::create_dir_all(&new_buffer_parent).unwrap();
    let snap = engine.handle().snapshot().unwrap();
    assert_eq!(snap.storage_generation, 0);

    let mut patch = ConfigPatch::default();
    patch.buffer_root = Some(new_buffer_parent);
    let updated = engine
        .handle()
        .call(
            Command::SetConfig {
                expected_revision: snap.config_revision,
                patch,
            },
            Duration::from_secs(5),
        )
        .expect("trocar buffer_root");
    let new_gen = match updated {
        CommandReply::ConfigUpdated {
            storage_generation, ..
        } => storage_generation,
        other => panic!("resposta inesperada: {other:?}"),
    };
    assert_eq!(new_gen, 1);

    // Requisição na geração antiga (0) -> 410 Gone.
    let stale_resp = pool.handle_blocking(make_req(
        "GET",
        "http://izanagi-media.localhost/v1/0/1/video/init.mp4",
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(stale_resp.status, 410);

    // Grava uma sessão válida no novo buffer (gen=1) e verifica que o pool reabre o SQLite RO e responde 200.
    let (cur_gen, db_opt, root_opt) = engine.handle().media_reader().binding_snapshot().unwrap();
    assert_eq!(cur_gen, 1);
    let new_db = db_opt.unwrap();
    let new_root = root_opt.unwrap();

    let init_cfg = InitSegmentConfig::synthetic(1280, 720);
    let init_bytes = build_init_segment(&init_cfg).unwrap();
    let init_rel = "sessions/new_s1/init.mp4";
    let init_abs = new_root.resolve_safe_rel_path(init_rel).unwrap();
    fs::create_dir_all(init_abs.parent().unwrap()).unwrap();
    fs::write(&init_abs, &init_bytes).unwrap();

    let mut idx = StoreIndex::open(&new_db).unwrap();
    let game = idx.upsert_game("c:\\games\\nova.exe", "Nova").unwrap();
    let sess = idx
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: new_root.dir_string(),
            init_path: init_rel.to_string(),
            init_bytes: init_bytes.len() as u64,
            started_utc_ms: 1_750_000_000_000,
            qpc_origin: 1,
            qpc_frequency: 10_000_000,
            width: 1280,
            height: 720,
            config_hash: init_cfg.compute_config_hash_hex(),
        })
        .unwrap();

    let fresh_resp = pool.handle_blocking(make_req(
        "GET",
        &format!(
            "http://izanagi-media.localhost/v1/1/{}/video/init.mp4",
            sess.session_id
        ),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(fresh_resp.status, 200);
    assert_eq!(fresh_resp.header("Content-Type"), Some("video/mp4"));

    pool.shutdown();
    let _ = engine.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn reparse_point_or_symlink_escape_inside_buffer_returns_403() {
    let tmp = unique_dir("reparse");
    let (engine, db_path, root) = start_test_engine(&tmp);

    // Arquivo legítimo FORA do buffer.
    let outside_dir = tmp.join("OutsideSecret");
    fs::create_dir_all(&outside_dir).unwrap();
    let init_cfg = InitSegmentConfig::synthetic(1280, 720);
    let init_bytes = build_init_segment(&init_cfg).unwrap();
    fs::write(outside_dir.join("init.mp4"), &init_bytes).unwrap();

    // Cria junction (Windows, sem privilégios admin) ou symlink (Unix) dentro do buffer apontando para fora.
    let sessions_dir = root.dir().join("sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let link_dir = sessions_dir.join("escaped");

    #[cfg(windows)]
    let link_created = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &link_dir.to_string_lossy(),
            &outside_dir.to_string_lossy(),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    #[cfg(unix)]
    let link_created = std::os::unix::fs::symlink(&outside_dir, &link_dir).is_ok();

    assert!(link_created, "falha ao criar junction/symlink de teste");

    let mut index = StoreIndex::open(&db_path).unwrap();
    let game = index.upsert_game("c:\\games\\esc.exe", "Escape").unwrap();
    let sess = index
        .create_session(&NewSessionParams {
            game_id: game.game_id,
            root_path: root.dir_string(),
            init_path: "sessions/escaped/init.mp4".to_string(),
            init_bytes: init_bytes.len() as u64,
            started_utc_ms: 1_750_000_000_000,
            qpc_origin: 1,
            qpc_frequency: 10_000_000,
            width: 1280,
            height: 720,
            config_hash: init_cfg.compute_config_hash_hex(),
        })
        .unwrap();

    let pool = MediaReadPool::start_with_options(engine.handle().media_reader(), false, None)
        .expect("start pool");
    let resp = pool.handle_blocking(make_req(
        "GET",
        &format!(
            "http://izanagi-media.localhost/v1/0/{}/video/init.mp4",
            sess.session_id
        ),
        Some(PROD_WEBVIEW_ORIGIN),
    ));
    assert_eq!(
        resp.status, 403,
        "reparse point/junction/symlink fora do buffer deve ser bloqueado com 403"
    );
    let body_text = String::from_utf8_lossy(&resp.body);
    assert!(!body_text.contains("OutsideSecret"));

    pool.shutdown();
    let _ = engine.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn save_last_without_media_returns_a_user_facing_message() {
    let tmp = unique_dir("save-empty");
    let (engine, _, _) = start_test_engine(&tmp);
    let result = engine.handle().call(Command::SaveLast { seconds: 30, upload: false }, Duration::from_secs(5));
    assert!(matches!(result, Err(izanagi_core::CoreError::InvalidState { message })
        if message == "Ainda não há nenhuma gravação disponível para salvar os últimos 30 s."));
    let _ = engine.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}
