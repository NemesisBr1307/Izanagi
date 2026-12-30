use izanagi_core::engine::actor::BreakReason;
use izanagi_core::media::{
    build_fragment_m4s, build_init_segment, build_synthetic_fragment_tracks,
    extract_init_codecs_info, inspect_projected_fragment, inspect_projected_init,
    project_fragment_single_track_bytes, project_init_segment_single_track, sha256_bytes,
    validate_init_segment, AudioTrimMap, FragmentMetadataInput, FragmentProjectionOutcome,
    FragmentValidationContext, InitSegmentConfig, MediaError, ProjectedTrackKind,
    TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};

#[test]
fn init_projection_produces_single_trak_single_trex_preserves_ids_and_codecs() {
    let cfg = InitSegmentConfig::synthetic(1920, 1080);
    let five_track_init = build_init_segment(&cfg).expect("build 5-track init.mp4");

    // Validador de 5 trilhas do armazenamento persistido permanece íntegro.
    let parsed_5 = validate_init_segment(&five_track_init).expect("init 5 trilhas válido");
    assert_eq!(parsed_5.track_ids, vec![1, 2, 3, 4, 5]);

    // Extração real dos codecs a partir de avcC e esds (67 4D 40 28 -> avc1.4D4028; 11 90 -> mp4a.40.2).
    let codecs = extract_init_codecs_info(&five_track_init).expect("extrair codecs reais");
    assert_eq!(codecs.video_codec, "avc1.4D4028");
    assert_eq!(codecs.audio_codec, "mp4a.40.2");
    assert_eq!(codecs.width, 1920);
    assert_eq!(codecs.height, 1080);

    // Projeção de vídeo (ID 1)
    let video_init = project_init_segment_single_track(&five_track_init, ProjectedTrackKind::Video)
        .expect("projetar init de vídeo");
    let v_summary = inspect_projected_init(&video_init).expect("inspecionar init de vídeo");
    assert!(v_summary.has_ftyp);
    assert_eq!(v_summary.next_track_id, 6);
    assert_eq!(v_summary.trak_ids, vec![TRACK_ID_VIDEO]);
    assert_eq!(v_summary.trex_ids, vec![TRACK_ID_VIDEO]);
    assert!(v_summary.has_avcc);
    assert!(!v_summary.has_esds);
    assert_eq!(v_summary.video_codec.as_deref(), Some("avc1.4D4028"));

    // Projeção de áudio Mix (ID 5)
    let audio_init =
        project_init_segment_single_track(&five_track_init, ProjectedTrackKind::MixAudio)
            .expect("projetar init de áudio Mix");
    let a_summary = inspect_projected_init(&audio_init).expect("inspecionar init de áudio Mix");
    assert!(a_summary.has_ftyp);
    assert_eq!(a_summary.next_track_id, 6);
    assert_eq!(a_summary.trak_ids, vec![TRACK_ID_MIX_AUDIO]);
    assert_eq!(a_summary.trex_ids, vec![TRACK_ID_MIX_AUDIO]);
    assert!(!a_summary.has_avcc);
    assert!(a_summary.has_esds);
    assert_eq!(a_summary.audio_codec.as_deref(), Some("mp4a.40.2"));
}

#[test]
fn fragment_projection_preserves_id_tfdt_sample_hashes_and_omits_uuid() {
    let init_cfg = InitSegmentConfig::synthetic(1280, 720);
    let config_hash = init_cfg.compute_config_hash_bytes();
    let video_tfdt = 900_000u64;
    let audio_tfdt = 481_280u64;
    let tracks = build_synthetic_fragment_tracks(video_tfdt, audio_tfdt, 5_000, 12_000);

    let meta_in = FragmentMetadataInput {
        session_id: 42,
        seq: 7,
        run_no: 2,
        start_ms: 10_000,
        end_ms: 15_000,
        start_utc_ms: 1_750_000_010_000,
        end_utc_ms: 1_750_000_015_000,
        break_reason: BreakReason::Focus,
        source_mask: 7,
        audio_trims: AudioTrimMap::default(),
        config_hash_sha256: config_hash,
    };
    let built = build_fragment_m4s(&tracks, &meta_in).expect("build fragmento 5 trilhas");

    let ctx = FragmentValidationContext {
        expected_session_id: Some(42),
        expected_seq: Some(7),
        expected_config_hash: Some(&config_hash),
        ..Default::default()
    };

    // 1) Projeção de Vídeo (ID 1)
    let projected_video = match project_fragment_single_track_bytes(
        &built.bytes,
        ProjectedTrackKind::Video,
        &ctx,
    )
    .expect("projetar vídeo")
    {
        FragmentProjectionOutcome::Projected(b) => b,
        FragmentProjectionOutcome::TrackAbsent => panic!("vídeo não pode estar ausente"),
    };
    let v_sum = inspect_projected_fragment(&projected_video).expect("inspecionar vídeo projetado");
    assert!(!v_sum.has_uuid_box, "uuid privado deve ser removido");
    assert_eq!(v_sum.traf_count, 1);
    assert_eq!(v_sum.sequence_number, 7);
    assert_eq!(v_sum.track_id, TRACK_ID_VIDEO);
    assert_eq!(v_sum.tfdt, video_tfdt, "tfdt original não pode ser reescrito");
    assert_eq!(v_sum.tfhd_flags, 0x020000);

    // Comparação por hash das amostras comprimidas contra as amostras de origem (somente em testes).
    let src_video = tracks.iter().find(|t| t.track_id == TRACK_ID_VIDEO).unwrap();
    assert_eq!(v_sum.samples.len(), src_video.samples.len());
    for (proj_s, orig_s) in v_sum.samples.iter().zip(src_video.samples.iter()) {
        assert_eq!(proj_s.duration, orig_s.duration);
        assert_eq!(proj_s.flags, orig_s.flags);
        let proj_bytes =
            &projected_video[proj_s.offset_in_fragment..proj_s.offset_in_fragment + proj_s.size];
        assert_eq!(sha256_bytes(proj_bytes), sha256_bytes(&orig_s.data));
    }

    // 2) Projeção de Áudio Mix (ID 5)
    let projected_audio = match project_fragment_single_track_bytes(
        &built.bytes,
        ProjectedTrackKind::MixAudio,
        &ctx,
    )
    .expect("projetar áudio Mix")
    {
        FragmentProjectionOutcome::Projected(b) => b,
        FragmentProjectionOutcome::TrackAbsent => panic!("Mix presente não pode ser TrackAbsent"),
    };
    let a_sum = inspect_projected_fragment(&projected_audio).expect("inspecionar áudio projetado");
    assert!(!a_sum.has_uuid_box, "uuid privado deve ser removido");
    assert_eq!(a_sum.traf_count, 1);
    assert_eq!(a_sum.sequence_number, 7);
    assert_eq!(a_sum.track_id, TRACK_ID_MIX_AUDIO);
    assert_eq!(a_sum.tfdt, audio_tfdt, "tfdt original de áudio preservado");

    let src_mix = tracks
        .iter()
        .find(|t| t.track_id == TRACK_ID_MIX_AUDIO)
        .unwrap();
    assert_eq!(a_sum.samples.len(), src_mix.samples.len());
    for (proj_s, orig_s) in a_sum.samples.iter().zip(src_mix.samples.iter()) {
        assert_eq!(proj_s.duration, orig_s.duration);
        assert_eq!(proj_s.flags, orig_s.flags);
        let proj_bytes =
            &projected_audio[proj_s.offset_in_fragment..proj_s.offset_in_fragment + proj_s.size];
        assert_eq!(sha256_bytes(proj_bytes), sha256_bytes(&orig_s.data));
    }
}

#[test]
fn fragment_projection_returns_track_absent_when_mix_missing_and_rejects_truncated_or_mismatched() {
    let init_cfg = InitSegmentConfig::synthetic(1280, 720);
    let config_hash = init_cfg.compute_config_hash_bytes();
    let mut tracks = build_synthetic_fragment_tracks(0, 0, 5_000, 4_000);
    // Remove Mix (ID 5) preservando vídeo (ID 1) e demais trilhas.
    tracks.retain(|t| t.track_id != TRACK_ID_MIX_AUDIO);

    let meta_in = FragmentMetadataInput {
        session_id: 99,
        seq: 1,
        run_no: 1,
        start_ms: 0,
        end_ms: 5_000,
        start_utc_ms: 1_750_000_000_000,
        end_utc_ms: 1_750_000_005_000,
        break_reason: BreakReason::Initial,
        source_mask: 1,
        audio_trims: AudioTrimMap::default(),
        config_hash_sha256: config_hash,
    };
    let built = build_fragment_m4s(&tracks, &meta_in).expect("build fragmento sem Mix");

    let ctx = FragmentValidationContext {
        expected_session_id: Some(99),
        expected_seq: Some(1),
        expected_config_hash: Some(&config_hash),
        ..Default::default()
    };

    // Vídeo projeta normalmente.
    assert!(matches!(
        project_fragment_single_track_bytes(&built.bytes, ProjectedTrackKind::Video, &ctx),
        Ok(FragmentProjectionOutcome::Projected(_))
    ));
    // Mix ausente retorna TrackAbsent (para a casca responder 204 No Content).
    assert_eq!(
        project_fragment_single_track_bytes(&built.bytes, ProjectedTrackKind::MixAudio, &ctx)
            .expect("Mix ausente não é erro"),
        FragmentProjectionOutcome::TrackAbsent
    );

    // Caixa truncada deve falhar com InvalidFragment.
    let truncated = &built.bytes[..built.bytes.len() - 17];
    assert!(matches!(
        project_fragment_single_track_bytes(truncated, ProjectedTrackKind::Video, &ctx),
        Err(MediaError::InvalidFragment(_))
    ));

    // Divergência de session_id / seq / config_hash deve ser rejeitada.
    let wrong_session_ctx = FragmentValidationContext {
        expected_session_id: Some(100),
        ..ctx
    };
    assert!(matches!(
        project_fragment_single_track_bytes(
            &built.bytes,
            ProjectedTrackKind::Video,
            &wrong_session_ctx
        ),
        Err(MediaError::InvalidFragment(_))
    ));

    let wrong_hash = [0xAAu8; 32];
    let wrong_hash_ctx = FragmentValidationContext {
        expected_config_hash: Some(&wrong_hash),
        ..ctx
    };
    assert!(matches!(
        project_fragment_single_track_bytes(
            &built.bytes,
            ProjectedTrackKind::Video,
            &wrong_hash_ctx
        ),
        Err(MediaError::InvalidFragment(_))
    ));

    // Verifica que a projeção em runtime NÃO recalcula SHA-256: corromper apenas o digest
    // armazenado na caixa `uuid` (sem alterar bounds ou campos estruturais) não quebra o hot path,
    // enquanto a recuperação (`parse_and_verify_fragment_m4s`) continua detectando DigestMismatch.
    let mut altered_digest = built.bytes.clone();
    let last_idx = altered_digest.len() - 1;
    altered_digest[last_idx] ^= 0xFF;
    assert!(matches!(
        project_fragment_single_track_bytes(&altered_digest, ProjectedTrackKind::Video, &ctx),
        Ok(FragmentProjectionOutcome::Projected(_))
    ));
    assert!(matches!(
        izanagi_core::media::parse_and_verify_fragment_m4s(&altered_digest),
        Err(MediaError::DigestMismatch)
    ));
}
