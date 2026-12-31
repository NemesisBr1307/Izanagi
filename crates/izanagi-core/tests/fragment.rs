use izanagi_core::capture::{
    select_h264_encoder_candidates, CaptureError, EncoderMode, H264EncoderConfig,
    DEFAULT_SEGMENT_DURATION_SECS,
};
use izanagi_core::engine::actor::BreakReason;
use izanagi_core::engine::clock::HNS_PER_SECOND;
use izanagi_core::engine::config::AppConfig;
use izanagi_core::media::{
    annex_b_to_avcc, avcc_contains_idr, build_init_segment, default_synthetic_aac_asc,
    default_synthetic_h264_sps_pps, extract_sps_pps_from_annex_b, parse_and_verify_fragment_m4s,
    prepend_annex_b_sps_pps_if_missing, publish_sealed_video_segment, validate_init_segment,
    AudioTrimMap, InitSegmentConfig, MediaError, VideoAssemblerConfig, VideoFragmentAssembler,
    VideoTimestampSequencer, DEFAULT_SEGMENT_DURATION_90K, NAL_TYPE_IDR_SLICE,
    NAL_TYPE_NON_IDR_SLICE, NAL_TYPE_SEI, SAMPLE_FLAG_NON_SYNC, SAMPLE_FLAG_SYNC_IDR,
    STATIC_MENU_CADENCE_90K, TRACK_ID_VIDEO,
};
use izanagi_core::store::{ManagedBufferRoot, NewSessionParams, SegmentWriter, StoreIndex};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(label: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("izanagi-b6-{label}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("criar diretório temporário de teste B6");
    dir
}

fn synthetic_annex_b_idr(with_param_sets: bool, use_3_byte_sc: bool, tag_byte: u8) -> Vec<u8> {
    let (sps, pps) = default_synthetic_h264_sps_pps();
    let sc: &[u8] = if use_3_byte_sc {
        &[0x00, 0x00, 0x01]
    } else {
        &[0x00, 0x00, 0x00, 0x01]
    };

    let mut out = Vec::new();
    // AUD opcional (tipo 9) que deve ser descartado na conversão AVCC.
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x09, 0x10]);
    if with_param_sets {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(&sps);
        out.extend_from_slice(sc);
        out.extend_from_slice(&pps);
    }
    // SEI (tipo 6) seguido da fatia IDR (tipo 5).
    out.extend_from_slice(sc);
    out.extend_from_slice(&[0x06, 0x05, 0x02, 0xAA, 0xBB]);
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    out.extend_from_slice(&[0x65, 0x88, 0x84, 0x21, tag_byte, 0xFF, 0x01, 0x02]);
    out
}

fn synthetic_annex_b_p_frame(use_3_byte_sc: bool, tag_byte: u8) -> Vec<u8> {
    let mut out = Vec::new();
    if use_3_byte_sc {
        out.extend_from_slice(&[0x00, 0x00, 0x01]);
    } else {
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    }
    out.extend_from_slice(&[0x41, 0x9A, 0x22, tag_byte, 0x10, 0x20]);
    out
}

#[test]
fn annex_b_to_avcc_handles_3_and_4_byte_start_codes_extracts_sps_pps_and_strips_aud() {
    let (expected_sps, expected_pps) = default_synthetic_h264_sps_pps();
    let annex_b = synthetic_annex_b_idr(true, true, 0x7A);

    let avcc = annex_b_to_avcc(&annex_b).expect("conversão Annex-B -> AVCC");
    assert!(avcc.is_idr);
    assert_eq!(avcc.vcl_nal_count, 1);
    assert_eq!(avcc.sps.as_deref(), Some(expected_sps.as_slice()));
    assert_eq!(avcc.pps.as_deref(), Some(expected_pps.as_slice()));
    assert!(avcc_contains_idr(&avcc.avcc_payload).expect("validar AVCC IDR"));

    // Percorre manualmente os prefixos big-endian de 4 bytes: deve conter apenas SEI + IDR.
    let mut pos = 0usize;
    let mut nal_types = Vec::new();
    while pos < avcc.avcc_payload.len() {
        let len = u32::from_be_bytes([
            avcc.avcc_payload[pos],
            avcc.avcc_payload[pos + 1],
            avcc.avcc_payload[pos + 2],
            avcc.avcc_payload[pos + 3],
        ]) as usize;
        pos += 4;
        let nal = &avcc.avcc_payload[pos..pos + len];
        nal_types.push(nal[0] & 0x1F);
        pos += len;
    }
    assert_eq!(pos, avcc.avcc_payload.len());
    assert_eq!(nal_types, vec![NAL_TYPE_SEI, NAL_TYPE_IDR_SLICE]);

    // P-frame com start code de 3 bytes.
    let p_annex = synthetic_annex_b_p_frame(true, 0x33);
    let p_avcc = annex_b_to_avcc(&p_annex).expect("converter P-frame");
    assert!(!p_avcc.is_idr);
    assert!(!avcc_contains_idr(&p_avcc.avcc_payload).expect("validar AVCC P-frame"));
    assert_eq!(p_avcc.avcc_payload[4] & 0x1F, NAL_TYPE_NON_IDR_SLICE);

    // Pacote contendo apenas SPS/PPS (sem VCL) deve ser rejeitado.
    let mut only_param_sets = Vec::new();
    only_param_sets.extend_from_slice(&[0, 0, 0, 1]);
    only_param_sets.extend_from_slice(&expected_sps);
    only_param_sets.extend_from_slice(&[0, 0, 1]);
    only_param_sets.extend_from_slice(&expected_pps);
    assert!(matches!(
        annex_b_to_avcc(&only_param_sets),
        Err(MediaError::InvalidFragment(_))
    ));

    // Prefixação defensiva de SPS/PPS quando IDR chega sem parameter sets.
    let bare_idr = synthetic_annex_b_idr(false, false, 0x11);
    assert_eq!(extract_sps_pps_from_annex_b(&bare_idr), (None, None));
    let repaired = prepend_annex_b_sps_pps_if_missing(&bare_idr, &expected_sps, &expected_pps);
    assert_eq!(
        extract_sps_pps_from_annex_b(&repaired),
        (Some(expected_sps), Some(expected_pps))
    );
}

#[test]
fn extracted_sps_pps_build_valid_init_mp4_with_avcc() {
    let idr_annex = synthetic_annex_b_idr(true, false, 0x55);
    let (sps, pps) = extract_sps_pps_from_annex_b(&idr_annex);
    let cfg = InitSegmentConfig {
        width: 1920,
        height: 1080,
        sps: sps.expect("SPS extraído"),
        pps: pps.expect("PPS extraído"),
        aac_audio_specific_config: default_synthetic_aac_asc(),
        aac_bitrate_bps: 128_000,
    };

    let init_bytes = build_init_segment(&cfg).expect("gerar init.mp4 com avcC real");
    let parsed = validate_init_segment(&init_bytes).expect("validar init.mp4 via mp4-atom");
    assert!(parsed.has_avcc);
    assert_eq!(parsed.esds_count, 4);
    assert_eq!(parsed.track_ids, vec![1, 2, 3, 4, 5]);
}

#[test]
fn assembler_drops_leading_p_frames_and_enforces_idr_start_on_initial_and_resume() {
    let mut assembler = VideoFragmentAssembler::new(VideoAssemblerConfig::new(1920, 1080, 60));
    let start_utc = 1_735_000_000_000i64;

    // 3 P-frames iniciais antes do primeiro IDR devem ser descartados.
    for i in 0..3u64 {
        assert!(assembler.should_request_idr(i * 1_500));
        let p = synthetic_annex_b_p_frame(false, i as u8);
        let sealed = assembler
            .push_annex_b_packet(&p, i * 1_500, start_utc + (i as i64 * 16))
            .expect("P-frame descartado antes do sync");
        assert!(sealed.is_none());
    }
    assert_eq!(assembler.dropped_non_idr_before_sync(), 3);
    assert!(assembler.is_awaiting_idr());
    assert!(assembler.take_pending_init_config().is_none());

    // Tentativa de injetar P-frame rotulado falsamente como IDR também é rejeitada pela inspeção NAL.
    let fake_idr_avcc = annex_b_to_avcc(&synthetic_annex_b_p_frame(false, 0xEE))
        .unwrap()
        .avcc_payload;
    assert!(assembler
        .push_avcc_sample(fake_idr_avcc, true, 4_500, start_utc + 50)
        .unwrap()
        .is_none());
    assert_eq!(assembler.dropped_non_idr_before_sync(), 4);

    // Primeiro IDR real abre o segmento 1 e disponibiliza SPS/PPS para init.mp4.
    let idr0 = synthetic_annex_b_idr(true, false, 0x01);
    assert!(assembler
        .push_annex_b_packet(&idr0, 0, start_utc)
        .unwrap()
        .is_none());
    assert!(!assembler.is_awaiting_idr());
    let init_cfg = assembler
        .take_pending_init_config()
        .expect("InitSegmentConfig disponível após 1º IDR");
    assert_eq!(init_cfg.width, 1920);
    assert_eq!(init_cfg.height, 1080);
    // Só emite uma vez por sessão.
    assert!(assembler.take_pending_init_config().is_none());

    // Alimenta P-frames até 1,983 s: ainda não pede IDR.
    for frame in 1..120u64 {
        let pts = frame * 1_500;
        assert!(!assembler.should_request_idr(pts));
        let p = synthetic_annex_b_p_frame(false, (frame & 0xFF) as u8);
        assert!(assembler
            .push_annex_b_packet(&p, pts, start_utc + (frame as i64 * 1000 / 60))
            .unwrap()
            .is_none());
    }

    // Em t = 2,0 s (180_000 ticks), assembler sinaliza solicitação de IDR para o encoder.
    assert!(assembler.should_request_idr(DEFAULT_SEGMENT_DURATION_90K));
    let idr1 = synthetic_annex_b_idr(false, false, 0x02);
    let seg1 = assembler
        .push_annex_b_packet(&idr1, DEFAULT_SEGMENT_DURATION_90K, start_utc + 2_000)
        .unwrap()
        .expect("segmento 1 fechado exatamente na fronteira de 2 s");

    assert_eq!(seg1.seq, 1);
    assert_eq!(seg1.run_no, 1);
    assert_eq!(seg1.break_reason, BreakReason::Initial);
    assert_eq!(seg1.base_video_pts_90k, 0);
    assert_eq!(seg1.total_duration_90k, DEFAULT_SEGMENT_DURATION_90K);
    assert_eq!(seg1.video_track.samples.len(), 120);
    assert_eq!(seg1.video_track.samples[0].flags, SAMPLE_FLAG_SYNC_IDR);
    assert!(avcc_contains_idr(&seg1.video_track.samples[0].data).unwrap());
    assert_eq!(seg1.video_track.samples[1].flags, SAMPLE_FLAG_NON_SYNC);

    // Simula pausa Paused(A) -> retomada com BreakReason::Focus.
    let seg2_before_pause = assembler
        .notify_resume_from_pause(BreakReason::Focus)
        .unwrap()
        .expect("segmento aberto antes da pausa foi selado");
    assert_eq!(seg2_before_pause.seq, 2);
    assert_eq!(seg2_before_pause.run_no, 1);
    assert!(assembler.is_awaiting_idr());
    assert!(assembler.should_request_idr(900_000));

    // P-frames pós-retomada antes do IDR forçado são descartados.
    let post_pause_p = synthetic_annex_b_p_frame(false, 0x99);
    assert!(assembler
        .push_annex_b_packet(&post_pause_p, 900_000, start_utc + 10_000)
        .unwrap()
        .is_none());
    assert_eq!(assembler.dropped_non_idr_before_sync(), 5);

    // IDR pós-retomada abre segmento 3 com run_no=2 e BreakReason::Focus.
    let idr_resume = synthetic_annex_b_idr(false, false, 0x03);
    assert!(assembler
        .push_annex_b_packet(&idr_resume, 901_500, start_utc + 10_016)
        .unwrap()
        .is_none());
    let seg3 = assembler
        .flush_open_segment()
        .unwrap()
        .expect("segmento 3 selado no flush");
    assert_eq!(seg3.seq, 3);
    assert_eq!(seg3.run_no, 2);
    assert_eq!(seg3.break_reason, BreakReason::Focus);
    assert_eq!(seg3.video_track.samples[0].flags, SAMPLE_FLAG_SYNC_IDR);
    assert!(avcc_contains_idr(&seg3.video_track.samples[0].data).unwrap());
}

#[test]
fn video_timestamp_sequencer_handles_60fps_to_1fps_static_menu_and_back_without_drift() {
    let origin_100ns = 50_000_000_000i64;
    let mut seq = VideoTimestampSequencer::with_origin_100ns(60, origin_100ns);
    let mut legacy = VideoAssemblerConfig::new(1920, 1080, 60);
    legacy.target_segment_duration_ms = 5_000;
    let mut assembler = VideoFragmentAssembler::new(legacy);
    let start_utc = 1_735_100_000_000i64;
    let mut sealed_segments = Vec::new();

    // Fase 1: 3 segundos a 60 fps (180 quadros: 0.000 s .. 2.983 s).
    for f in 0..180i64 {
        let t_100ns = origin_100ns + (f * HNS_PER_SECOND) / 60;
        let norm = seq.normalize_frame(t_100ns).expect("normalizar 60 fps");
        assert!(!norm.is_static_keepalive);
        let force_idr = assembler.should_request_idr(norm.pts_90k);
        let pkt = if force_idr {
            synthetic_annex_b_idr(f == 0, false, (f & 0xFF) as u8)
        } else {
            synthetic_annex_b_p_frame(false, (f & 0xFF) as u8)
        };
        if let Some(s) = assembler
            .push_annex_b_packet(&pkt, norm.pts_90k, start_utc + norm.relative_ms as i64)
            .unwrap()
        {
            sealed_segments.push(s);
        }
    }

    // Antes de completar 1 segundo parado, NÃO deve emitir keepalive.
    let last_real_100ns = origin_100ns + (179 * HNS_PER_SECOND) / 60;
    assert!(!seq.should_emit_static_keepalive(last_real_100ns + 5_000_000));

    // Fase 2: 3 segundos de menu estático (cadência 1 fps em t = 4s, 5s, 6s).
    for static_sec in [4i64, 5, 6] {
        let now_100ns = origin_100ns + static_sec * HNS_PER_SECOND;
        assert!(seq.should_emit_static_keepalive(now_100ns));
        let keepalive = seq
            .emit_static_keepalive(now_100ns)
            .unwrap()
            .expect("emitir keepalive de 1 fps");
        assert!(keepalive.is_static_keepalive);
        assert_eq!(keepalive.pts_90k, (static_sec as u64) * STATIC_MENU_CADENCE_90K);

        let force_idr = assembler.should_request_idr(keepalive.pts_90k);
        let pkt = if force_idr {
            synthetic_annex_b_idr(false, false, static_sec as u8)
        } else {
            synthetic_annex_b_p_frame(false, static_sec as u8)
        };
        if let Some(s) = assembler
            .push_annex_b_packet(
                &pkt,
                keepalive.pts_90k,
                start_utc + keepalive.relative_ms as i64,
            )
            .unwrap()
        {
            sealed_segments.push(s);
        }
    }

    // Fase 3: volta para 60 fps de t = 6.016 s até t = 10.000 s (inclui fronteira exata em 10 s).
    for f in 361..=600i64 {
        let t_100ns = origin_100ns + (f * HNS_PER_SECOND) / 60;
        let norm = seq.normalize_frame(t_100ns).expect("normalizar retomada 60 fps");
        assert!(!norm.is_static_keepalive);
        let force_idr = assembler.should_request_idr(norm.pts_90k);
        let pkt = if force_idr {
            synthetic_annex_b_idr(false, false, (f & 0xFF) as u8)
        } else {
            synthetic_annex_b_p_frame(false, (f & 0xFF) as u8)
        };
        if let Some(s) = assembler
            .push_annex_b_packet(&pkt, norm.pts_90k, start_utc + norm.relative_ms as i64)
            .unwrap()
        {
            sealed_segments.push(s);
        }
    }

    assert_eq!(sealed_segments.len(), 2);

    // Segmento 1 cobre 0 s .. 5 s (3 s a 60 fps + transição para menu estático 1 fps).
    let seg1 = &sealed_segments[0];
    assert_eq!(seg1.base_video_pts_90k, 0);
    assert_eq!(seg1.total_duration_90k, 450_000);
    let sum1: u64 = seg1
        .video_track
        .samples
        .iter()
        .map(|s| u64::from(s.duration))
        .sum();
    assert_eq!(sum1, 450_000);
    // Verifica que todas as durações são estritamente positivas e a amostra de menu estático tem 90_000 ticks (1 s).
    assert!(seg1.video_track.samples.iter().all(|s| s.duration >= 1));
    assert_eq!(
        seg1.video_track.samples.last().unwrap().duration,
        STATIC_MENU_CADENCE_90K as u32
    );

    // Segmento 2 cobre 5 s .. 10 s (menu estático 1 fps -> volta suave a 60 fps, zero deriva).
    let seg2 = &sealed_segments[1];
    assert_eq!(seg2.base_video_pts_90k, 450_000);
    assert_eq!(seg2.total_duration_90k, 450_000);
    let sum2: u64 = seg2
        .video_track
        .samples
        .iter()
        .map(|s| u64::from(s.duration))
        .sum();
    assert_eq!(sum2, 450_000);
    assert_eq!(
        seg2.video_track.samples[0].duration,
        STATIC_MENU_CADENCE_90K as u32
    );
    // O truncamento em 100 ns e depois em 90 kHz desloca um tick entre quadros.
    // Os quadros 597..600 ainda somam exatamente 4_500 ticks (50 ms).
    let samples = &seg2.video_track.samples;
    let [a, b, c] = samples.last_chunk::<3>().unwrap();
    assert_eq!([a.duration, b.duration, c.duration], [1_499, 1_500, 1_501]);
}

#[test]
fn software_h264_fallback_is_strictly_opt_in_and_ranks_vendor_hw_first() {
    let sw_only = vec!["Microsoft H264 Video Encoder MFT".to_string()];

    // Padrão do MVP: allow_software_h264 == false -> nunca cai silenciosamente para software.
    let default_cfg = AppConfig::default();
    assert!(!default_cfg.allow_software_h264);
    let enc_cfg = H264EncoderConfig::from_app_config(&default_cfg, 1920, 1080);
    assert!(!enc_cfg.allow_software_fallback);
    assert_eq!(DEFAULT_SEGMENT_DURATION_SECS, 2);
    assert_eq!(
        enc_cfg.gop_frames(),
        default_cfg.fps * DEFAULT_SEGMENT_DURATION_SECS
    );
    enc_cfg.validate().expect("config padrão válida");

    let rejected = select_h264_encoder_candidates(&[], &sw_only, 0x10DE, false);
    assert!(matches!(
        rejected,
        Err(CaptureError::MediaFoundationUnavailable(_))
    ));

    // Quando explicitamente autorizado (allow_software_fallback = true), permite o MFT de software.
    let opt_in = select_h264_encoder_candidates(&[], &sw_only, 0x10DE, true)
        .expect("opt-in deve autorizar software");
    assert_eq!(opt_in.len(), 1);
    assert_eq!(opt_in[0].mode, EncoderMode::Software);
    assert_eq!(opt_in[0].name, "Microsoft H264 Video Encoder MFT");

    // Com múltiplos encoders de hardware, prioriza o fabricante correspondente à GPU ativa (NVIDIA 0x10DE).
    let hw_list = vec![
        "Intel® Quick Sync Video H.264 Encoder MFT".to_string(),
        "NVIDIA H.264 Encoder MFT".to_string(),
        "AMDh264Encoder".to_string(),
    ];
    let ranked_hw_only = select_h264_encoder_candidates(&hw_list, &sw_only, 0x10DE, false)
        .expect("selecionar HW");
    assert_eq!(ranked_hw_only.len(), 3);
    assert_eq!(ranked_hw_only[0].name, "NVIDIA H.264 Encoder MFT");
    assert!(ranked_hw_only[0].vendor_match);
    assert!(ranked_hw_only
        .iter()
        .all(|c| c.mode == EncoderMode::Hardware));

    // Mesmo com opt-in ativo, software fica estritamente atrás de todos os MFTs de hardware.
    let ranked_with_opt_in = select_h264_encoder_candidates(&hw_list, &sw_only, 0x1002, true)
        .expect("selecionar HW + SW opt-in");
    assert_eq!(ranked_with_opt_in.len(), 4);
    assert_eq!(ranked_with_opt_in[0].name, "AMDh264Encoder");
    assert!(ranked_with_opt_in[0].vendor_match);
    assert_eq!(ranked_with_opt_in[3].mode, EncoderMode::Software);
}

#[test]
fn end_to_end_annex_b_to_m4s_ring_persistence_and_verification() {
    let temp_dir = make_temp_dir("ring-e2e");
    let db_path = temp_dir.join("index.sqlite");
    let managed_root =
        ManagedBufferRoot::initialize(&temp_dir, Some("b6-ring-test")).expect("criar raiz gerenciada");
    let mut index = StoreIndex::open(&db_path).expect("abrir StoreIndex");
    let writer = SegmentWriter::new();

    let start_utc = 1_735_200_000_000i64;
    let origin_100ns = 1_000_000_000i64;
    let mut sequencer = VideoTimestampSequencer::with_origin_100ns(60, origin_100ns);
    let mut assembler = VideoFragmentAssembler::new(VideoAssemblerConfig::new(1920, 1080, 60));

    let mut session_id: Option<i64> = None;
    let mut config_hash_bytes: Option<[u8; 32]> = None;
    let mut published = Vec::new();

    // Gera 10,5 segundos de vídeo a 60 fps (5 segmentos completos de 2 s + 1 segmento final de 0,5 s).
    for f in 0..=630i64 {
        let t_100ns = origin_100ns + (f * HNS_PER_SECOND) / 60;
        let norm = sequencer.normalize_frame(t_100ns).unwrap();
        let force_idr = assembler.should_request_idr(norm.pts_90k);
        let annex_b = if force_idr {
            synthetic_annex_b_idr(f == 0, f % 2 == 1, (f & 0xFF) as u8)
        } else {
            synthetic_annex_b_p_frame(f % 2 == 1, (f & 0xFF) as u8)
        };

        let maybe_sealed = assembler
            .push_annex_b_packet(&annex_b, norm.pts_90k, start_utc + norm.relative_ms as i64)
            .expect("empilhar pacote Annex-B");

        // Assim que SPS/PPS forem extraídos do 1º IDR, cria a sessão e grava init.mp4 real no anel.
        if let Some(init_cfg) = assembler.take_pending_init_config() {
            let hash_bytes = init_cfg.compute_config_hash_bytes();
            let hash_hex = init_cfg.compute_config_hash_hex();
            let game = index
                .upsert_game("game.exe", "Benchmark Game")
                .expect("registrar jogo no índice SQLite");
            let session = index
                .create_session(&NewSessionParams {
                    game_id: game.game_id,
                    root_path: managed_root.dir_string(),
                    init_path: "pending/init.mp4".to_string(),
                    init_bytes: 0,
                    started_utc_ms: start_utc,
                    qpc_origin: origin_100ns,
                    qpc_frequency: HNS_PER_SECOND,
                    width: init_cfg.width,
                    height: init_cfg.height,
                    config_hash: hash_hex,
                })
                .expect("criar sessão no índice SQLite");
            let sid = session.session_id;
            let written_init = writer
                .write_session_init(&mut index, sid, &managed_root, &init_cfg)
                .expect("gravar init.mp4 com avcC real");
            let init_disk = fs::read(&written_init.abs_path).expect("ler init.mp4 do disco");
            let parsed_init = validate_init_segment(&init_disk).expect("validar init.mp4 do disco");
            assert!(parsed_init.has_avcc);

            session_id = Some(sid);
            config_hash_bytes = Some(hash_bytes);
        }

        if let Some(sealed) = maybe_sealed {
            let pub_seg = publish_sealed_video_segment(
                &writer,
                &mut index,
                &managed_root,
                session_id.expect("session_id criado"),
                &sealed,
                Vec::new(),
                0,
                AudioTrimMap::default(),
                config_hash_bytes.expect("config_hash calculado"),
                Vec::new(),
                Vec::new(),
            )
            .expect("publicar segmento .m4s real");
            published.push(pub_seg);
        }
    }

    if let Some(last_sealed) = assembler.flush_open_segment().unwrap() {
        let pub_seg = publish_sealed_video_segment(
            &writer,
            &mut index,
            &managed_root,
            session_id.expect("session_id criado"),
            &last_sealed,
            Vec::new(),
            0,
            AudioTrimMap::default(),
            config_hash_bytes.expect("config_hash calculado"),
            Vec::new(),
            Vec::new(),
        )
        .expect("publicar segmento final .m4s");
        published.push(pub_seg);
    }

    assert_eq!(published.len(), 6);

    // Verifica cada arquivo .m4s diretamente do disco: BMFF + uuid SHA-256 + primeira amostra IDR AVCC no mdat!
    for (idx, seg) in published.iter().enumerate() {
        let bytes = fs::read(&seg.abs_path).expect("ler .m4s do disco");
        let verified =
            parse_and_verify_fragment_m4s(&bytes).expect("validar .m4s (moof/mdat/uuid/SHA-256)");
        assert_eq!(verified.sequence_number, (idx + 1) as u32);
        assert_eq!(verified.metadata.seq, (idx + 1) as u32);
        assert_eq!(verified.file_sha256_hex, seg.checksum);

        let video_tf = verified
            .tracks
            .iter()
            .find(|t| t.track_id == TRACK_ID_VIDEO)
            .expect("trilha de vídeo presente no moof");
        assert!(video_tf.first_sample_is_sync);
        assert!(video_tf.sample_count > 0);

        // Confirma que os bytes em mdat apontados pelo trun começam com payload AVCC válido contendo IDR.
        let data_start = video_tf.data_offset_from_moof as usize;
        let data_end = data_start + video_tf.total_payload_bytes as usize;
        assert!(data_end <= bytes.len());
        let first_sample_slice = &bytes[data_start..data_end];
        // Primeiro prefixo 4-byte BE (SEI) + segundo prefixo 4-byte BE (IDR) existem no mdat.
        assert!(first_sample_slice.len() >= 12);
        let first_nal_len = u32::from_be_bytes([
            first_sample_slice[0],
            first_sample_slice[1],
            first_sample_slice[2],
            first_sample_slice[3],
        ]) as usize;
        assert!(first_nal_len > 0 && 4 + first_nal_len <= first_sample_slice.len());
    }

    drop(index);
    let _ = fs::remove_dir_all(&temp_dir);
}

#[cfg(windows)]
#[test]
#[ignore = "Requer GPU/MFT H.264 real no Windows (execução isolada B10)"]
fn windows_mf_h264_encoder_encodes_synthetic_nv12_to_verified_m4s() {
    use izanagi_core::capture::MfH264Encoder;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    let width = 1280u32;
    let height = 720u32;
    let fps = 30u32;

    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .expect("criar ID3D11Device com suporte a vídeo");
    }
    let device = device.expect("device");
    let context = context.expect("context");

    // Cria textura NV12 sintética (plano Y gradiente + plano UV neutro 128).
    let y_bytes = (width * height) as usize;
    let uv_bytes = y_bytes / 2;
    let mut nv12_data = vec![128u8; y_bytes + uv_bytes];
    for row in 0..height as usize {
        for col in 0..width as usize {
            nv12_data[row * width as usize + col] = ((row + col) % 220 + 16) as u8;
        }
    }

    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init_data = D3D11_SUBRESOURCE_DATA {
        pSysMem: nv12_data.as_ptr() as *const _,
        SysMemPitch: width,
        SysMemSlicePitch: nv12_data.len() as u32,
    };
    let mut nv12_tex: Option<ID3D11Texture2D> = None;
    unsafe {
        device
            .CreateTexture2D(
                &desc,
                Some(&init_data as *const D3D11_SUBRESOURCE_DATA),
                Some(&mut nv12_tex),
            )
            .expect("criar textura NV12 sintética");
    }
    let nv12_tex = nv12_tex.expect("nv12_tex");

    let enc_cfg = H264EncoderConfig {
        width,
        height,
        fps,
        bitrate_bps: 4_000_000,
        segment_duration_secs: 5,
        allow_software_fallback: true,
        low_latency: true,
    };
    let mut encoder = MfH264Encoder::new(device, context, enc_cfg).expect("iniciar MfH264Encoder");
    let mut sequencer = VideoTimestampSequencer::with_origin_100ns(fps, 0);
    let mut assembler = VideoFragmentAssembler::new(VideoAssemblerConfig::new(width, height, fps));

    let frame_dur_100ns = HNS_PER_SECOND / i64::from(fps);
    let mut all_packets = Vec::new();
    for i in 0..12i64 {
        let pts_100ns = i * frame_dur_100ns;
        let force_idr = i == 0 || i == 6;
        let pkts = encoder
            .encode_nv12_texture(&nv12_tex, pts_100ns, frame_dur_100ns, force_idr)
            .expect("codificar textura NV12");
        all_packets.extend(pkts);
    }
    all_packets.extend(encoder.drain().expect("drain do encoder H.264"));
    assert!(!all_packets.is_empty(), "encoder deve produzir pacotes H.264");

    let base_utc = 1_735_300_000_000i64;
    for pkt in &all_packets {
        let norm = sequencer
            .normalize_frame(pkt.pts_100ns.max(0))
            .expect("normalizar PTS real do MFT");
        let _ = assembler
            .push_annex_b_packet(&pkt.annex_b, norm.pts_90k, base_utc + norm.relative_ms as i64)
            .expect("empilhar pacote real do MFT");
    }

    let init_cfg = assembler
        .init_config()
        .expect("SPS/PPS reais extraídos do encoder H.264");
    let init_bytes = build_init_segment(&init_cfg).expect("gerar init.mp4 real");
    assert!(validate_init_segment(&init_bytes).expect("validar init.mp4 real").has_avcc);

    let sealed = assembler
        .flush_open_segment()
        .expect("selar segmento real")
        .expect("segmento real não vazio");
    assert_eq!(sealed.video_track.samples[0].flags, SAMPLE_FLAG_SYNC_IDR);
    assert!(avcc_contains_idr(&sealed.video_track.samples[0].data).unwrap());
}
