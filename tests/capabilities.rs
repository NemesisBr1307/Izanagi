use mp4_atom::{
    Any, Avcc, Co64, Decode, Edts, Elst, Encode, Esds, ExtendedType, FourCC, Header, Moof,
    ReadFrom, Uuid,
};
use std::io::Cursor;
use std::path::Path;

fn wrap_box(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let total_size = u32::try_from(8 + body.len()).expect("box cabe em 32 bits");
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&total_size.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(body);
    out
}

fn build_synthetic_esds_aac_lc_48khz_stereo() -> Vec<u8> {
    // AudioSpecificConfig: AAC-LC (AOT=2), 48 kHz (idx=3), 2 canais -> [0x11, 0x90]
    let dec_specific = [0x05u8, 0x02, 0x11, 0x90];

    // DecoderConfigDescriptor (tag 0x04)
    let mut dec_config_body = Vec::new();
    dec_config_body.push(0x40); // objectTypeIndication: MPEG-4 Audio
    dec_config_body.push(0x15); // streamType: Audio (5 << 2 | 1)
    dec_config_body.extend_from_slice(&[0x00, 0x06, 0x00]); // bufferSizeDB: 1536
    dec_config_body.extend_from_slice(&128_000u32.to_be_bytes()); // maxBitrate
    dec_config_body.extend_from_slice(&128_000u32.to_be_bytes()); // avgBitrate
    dec_config_body.extend_from_slice(&dec_specific);

    let mut dec_config = Vec::with_capacity(2 + dec_config_body.len());
    dec_config.push(0x04);
    dec_config.push(dec_config_body.len() as u8);
    dec_config.extend_from_slice(&dec_config_body);

    // SLConfigDescriptor (tag 0x06, predefined = 2)
    let sl_config = [0x06u8, 0x01, 0x02];

    // ES_Descriptor (tag 0x03)
    let mut es_desc_body = Vec::new();
    es_desc_body.extend_from_slice(&1u16.to_be_bytes()); // ES_ID = 1
    es_desc_body.push(0x00); // flags
    es_desc_body.extend_from_slice(&dec_config);
    es_desc_body.extend_from_slice(&sl_config);

    let mut body = Vec::with_capacity(4 + 2 + es_desc_body.len());
    body.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // FullBox v0, flags=0
    body.push(0x03);
    body.push(es_desc_body.len() as u8);
    body.extend_from_slice(&es_desc_body);

    wrap_box(b"esds", &body)
}

fn build_synthetic_moof_with_tfdt_v1_and_trun() -> Vec<u8> {
    // mfhd: FullBox v0 + sequence_number = 7
    let mut mfhd_body = Vec::with_capacity(8);
    mfhd_body.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    mfhd_body.extend_from_slice(&7u32.to_be_bytes());
    let mfhd = wrap_box(b"mfhd", &mfhd_body);

    // tfhd: FullBox v0, flags = 0x020000 (default-base-is-moof), track_id = 1
    let mut tfhd_body = Vec::with_capacity(8);
    tfhd_body.extend_from_slice(&[0x00, 0x02, 0x00, 0x00]);
    tfhd_body.extend_from_slice(&1u32.to_be_bytes());
    let tfhd = wrap_box(b"tfhd", &tfhd_body);

    // tfdt v1: 64-bit base_media_decode_time > u32::MAX
    let base_decode_time_64: u64 = 0x0000_0001_2000_0000;
    let mut tfdt_body = Vec::with_capacity(12);
    tfdt_body.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // version = 1
    tfdt_body.extend_from_slice(&base_decode_time_64.to_be_bytes());
    let tfdt = wrap_box(b"tfdt", &tfdt_body);

    // trun v0: data_offset (0x000001) + duration (0x000100) + size (0x000200) + flags (0x000400)
    let mut trun_body = Vec::new();
    trun_body.extend_from_slice(&[0x00, 0x00, 0x07, 0x01]); // v0, flags = 0x000701
    trun_body.extend_from_slice(&2u32.to_be_bytes()); // sample_count = 2
    trun_body.extend_from_slice(&160i32.to_be_bytes()); // data_offset = 160
    // Amostra 0 (IDR a 60 fps em escala 90 kHz -> 1500 ticks)
    trun_body.extend_from_slice(&1500u32.to_be_bytes());
    trun_body.extend_from_slice(&4096u32.to_be_bytes());
    trun_body.extend_from_slice(&0x0200_0000u32.to_be_bytes());
    // Amostra 1 (P-frame)
    trun_body.extend_from_slice(&1500u32.to_be_bytes());
    trun_body.extend_from_slice(&1024u32.to_be_bytes());
    trun_body.extend_from_slice(&0x0101_0000u32.to_be_bytes());
    let trun = wrap_box(b"trun", &trun_body);

    let mut traf_body = Vec::new();
    traf_body.extend_from_slice(&tfhd);
    traf_body.extend_from_slice(&tfdt);
    traf_body.extend_from_slice(&trun);
    let traf = wrap_box(b"traf", &traf_body);

    let mut moof_body = Vec::new();
    moof_body.extend_from_slice(&mfhd);
    moof_body.extend_from_slice(&traf);
    wrap_box(b"moof", &moof_body)
}

fn build_synthetic_edts_with_elst_v1_over_4gib() -> Vec<u8> {
    let mut elst_body = Vec::new();
    elst_body.extend_from_slice(&[0x01, 0x00, 0x00, 0x00]); // FullBox v1 (64-bit)
    elst_body.extend_from_slice(&2u32.to_be_bytes()); // entry_count = 2

    // Entrada 0: intervalo vazio real (media_time = -1) com duração > 4 GiB (u32::MAX)
    elst_body.extend_from_slice(&5_000_000_000u64.to_be_bytes());
    elst_body.extend_from_slice(&(-1i64).to_be_bytes());
    elst_body.extend_from_slice(&1i16.to_be_bytes());
    elst_body.extend_from_slice(&0i16.to_be_bytes());

    // Entrada 1: início da mídia compensando priming AAC (1024 amostras)
    elst_body.extend_from_slice(&900_000u64.to_be_bytes());
    elst_body.extend_from_slice(&1024i64.to_be_bytes());
    elst_body.extend_from_slice(&1i16.to_be_bytes());
    elst_body.extend_from_slice(&0i16.to_be_bytes());

    let elst = wrap_box(b"elst", &elst_body);
    wrap_box(b"edts", &elst)
}

#[test]
fn win32_mf_bindings_compile_without_build_rs() {
    let checked = izanagi::verify_win32_mf_bindings_compile();
    #[cfg(windows)]
    assert!(
        checked >= 20,
        "esperava verificação de todos os GUIDs e interfaces de 6.2 e 6.3"
    );
    #[cfg(not(windows))]
    assert_eq!(checked, 0);

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    assert!(
        !manifest_dir.join("build.rs").exists(),
        "não deve existir build.rs autoral no MVP"
    );
}

#[test]
fn probe_capabilities_never_aborts_and_serializes() {
    let caps = izanagi::probe_capabilities();
    assert!(!caps.platform.is_empty());

    let json = serde_json::to_string(&caps).expect("Capabilities deve serializar em JSON");
    assert!(json.contains("wgc_window_capture"));
    assert!(json.contains("process_audio_loopback"));
}

#[cfg(windows)]
#[test]
fn bcrypt_random_and_uuid_v4_generation() {
    let mut a = [0u8; 32];
    let mut b = [0u8; 32];
    izanagi::fill_secure_random(&mut a).expect("BCryptGenRandom deve gerar 32 bytes");
    izanagi::fill_secure_random(&mut b).expect("BCryptGenRandom deve gerar 32 bytes");
    assert_ne!(a, b);
    assert!(a.iter().any(|&x| x != 0));

    let uuid = izanagi::generate_uuid_v4().expect("UUID v4 via BCryptGenRandom");
    assert_eq!(uuid.len(), 36);
    assert_eq!(uuid.as_bytes()[14], b'4');
    assert!(matches!(uuid.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));

    let key = izanagi::generate_request_key_hex().expect("request_key 128-bit");
    assert_eq!(key.len(), 32);
}

#[test]
fn bmff_roundtrip_avcc_and_esds() {
    // SPS Main Profile (0x4D 0x40 0x28) e PPS mínimos válidos (sem start code Annex B).
    let sps = [
        0x67u8, 0x4D, 0x40, 0x28, 0x9A, 0x64, 0x03, 0xC0, 0x11, 0x3F, 0x2E, 0x02, 0x20, 0x00, 0x00,
        0x03, 0x00, 0x20, 0x00, 0x00, 0x07, 0x81, 0xE3, 0x06, 0x32, 0xC0,
    ];
    let pps = [0x68u8, 0xEE, 0x3C, 0x80];

    let avcc = Avcc::new(&sps, &pps).expect("construir Avcc a partir de SPS/PPS");
    let mut avcc_bytes = Vec::new();
    avcc.encode(&mut avcc_bytes).expect("encodar Avcc");
    assert_eq!(&avcc_bytes[4..8], b"avcC");

    let mut slice = avcc_bytes.as_slice();
    let decoded_avcc = Avcc::decode(&mut slice).expect("decodar Avcc");
    assert!(slice.is_empty());
    assert_eq!(decoded_avcc, avcc);
    assert_eq!(decoded_avcc.sequence_parameter_sets, vec![sps.to_vec()]);
    assert_eq!(decoded_avcc.picture_parameter_sets, vec![pps.to_vec()]);

    // ESDS AAC-LC 48 kHz estéreo (AudioSpecificConfig = [0x11, 0x90]).
    let esds_wire = build_synthetic_esds_aac_lc_48khz_stereo();
    let mut esds_slice = esds_wire.as_slice();
    let esds = Esds::decode(&mut esds_slice).expect("decodar Esds AAC-LC");
    assert!(esds_slice.is_empty());

    let mut esds_reencoded = Vec::new();
    esds.encode(&mut esds_reencoded).expect("re-encodar Esds");
    assert_eq!(&esds_reencoded[4..8], b"esds");
    assert!(
        esds_reencoded.windows(2).any(|w| w == [0x11, 0x90]),
        "AudioSpecificConfig [0x11, 0x90] deve ser preservado no Esds"
    );

    let mut esds_slice2 = esds_reencoded.as_slice();
    let esds2 = Esds::decode(&mut esds_slice2).expect("re-decodar Esds");
    assert!(esds_slice2.is_empty());
    assert_eq!(esds, esds2);
}

#[test]
fn bmff_roundtrip_moof_traf_tfhd_tfdt_v1_and_trun() {
    let wire = build_synthetic_moof_with_tfdt_v1_and_trun();

    let mut slice = wire.as_slice();
    let moof = Moof::decode(&mut slice).expect("decodar Moof sintético");
    assert!(slice.is_empty());

    let mut reencoded = Vec::new();
    moof.encode(&mut reencoded).expect("re-encodar Moof");
    assert_eq!(&reencoded[4..8], b"moof");
    assert!(reencoded.windows(4).any(|w| w == b"mfhd"));
    assert!(reencoded.windows(4).any(|w| w == b"traf"));
    assert!(reencoded.windows(4).any(|w| w == b"tfhd"));
    assert!(reencoded.windows(4).any(|w| w == b"tfdt"));
    assert!(reencoded.windows(4).any(|w| w == b"trun"));

    // Confirma preservação do timestamp 64-bit > u32::MAX no tfdt v1.
    let expected_tfdt_64 = 0x0000_0001_2000_0000u64.to_be_bytes();
    assert!(
        reencoded.windows(8).any(|w| w == expected_tfdt_64),
        "base_media_decode_time 64-bit do tfdt v1 deve ser preservado"
    );

    let mut slice2 = reencoded.as_slice();
    let moof2 = Moof::decode(&mut slice2).expect("re-decodar Moof");
    assert!(slice2.is_empty());
    assert_eq!(moof, moof2);

    let mut any_slice = reencoded.as_slice();
    let any_atom = Any::decode(&mut any_slice).expect("decodar Moof via Any");
    assert!(any_slice.is_empty());
    assert_eq!(any_atom, Any::from(moof));
}

#[test]
fn bmff_roundtrip_edts_elst_v1_co64_and_largesize_over_4gib() {
    // 1) Co64 com offsets explicitamente acima de 4 GiB.
    let co64 = Co64 {
        entries: vec![0x0000_0001_0000_1000u64, 0x0000_0002_8000_0000u64],
    };
    let mut co64_bytes = Vec::new();
    co64.encode(&mut co64_bytes).expect("encodar Co64");
    assert_eq!(&co64_bytes[4..8], b"co64");

    let mut co64_slice = co64_bytes.as_slice();
    let decoded_co64 = Co64::decode(&mut co64_slice).expect("decodar Co64");
    assert!(co64_slice.is_empty());
    assert_eq!(decoded_co64, co64);
    assert!(decoded_co64
        .entries
        .iter()
        .all(|&off| off > u64::from(u32::MAX)));

    // 2) Edts + Elst v1 com duração > 4 GiB e empty edit (-1).
    let edts_wire = build_synthetic_edts_with_elst_v1_over_4gib();
    let mut edts_slice = edts_wire.as_slice();
    let edts = Edts::decode(&mut edts_slice).expect("decodar Edts/Elst v1");
    assert!(edts_slice.is_empty());

    let mut edts_reencoded = Vec::new();
    edts.encode(&mut edts_reencoded)
        .expect("re-encodar Edts/Elst v1");
    assert_eq!(&edts_reencoded[4..8], b"edts");
    assert!(edts_reencoded.windows(4).any(|w| w == b"elst"));
    assert!(
        edts_reencoded
            .windows(8)
            .any(|w| w == 5_000_000_000u64.to_be_bytes()),
        "duração 64-bit > 4 GiB do elst v1 deve ser preservada"
    );
    assert!(
        edts_reencoded
            .windows(8)
            .any(|w| w == (-1i64).to_be_bytes()),
        "entrada vazia media_time = -1 do elst v1 deve ser preservada"
    );

    let mut edts_slice2 = edts_reencoded.as_slice();
    let edts2 = Edts::decode(&mut edts_slice2).expect("re-decodar Edts/Elst v1");
    assert!(edts_slice2.is_empty());
    assert_eq!(edts, edts2);

    // Também valida decodificação direta do Elst interno.
    let mut elst_slice = &edts_reencoded[8..];
    let elst = Elst::decode(&mut elst_slice).expect("decodar Elst diretamente");
    assert!(elst_slice.is_empty());
    assert_eq!(elst.entries.len(), 2);

    // 3) Header 64-bit (largesize > 4 GiB) para mdat sem carregar payload em RAM.
    let total_mdat_size: u64 = 5_000_000_000;
    let mut raw_header = Vec::with_capacity(16);
    raw_header.extend_from_slice(&1u32.to_be_bytes());
    raw_header.extend_from_slice(b"mdat");
    raw_header.extend_from_slice(&total_mdat_size.to_be_bytes());

    let mut cursor = Cursor::new(raw_header.as_slice());
    let header = Header::read_from(&mut cursor).expect("ler Header largesize > 4 GiB");
    assert_eq!(header.kind, FourCC::new(b"mdat"));
    assert_eq!(header.size, Some((total_mdat_size - 16) as usize));

    let mut reencoded_header = Vec::new();
    header
        .encode(&mut reencoded_header)
        .expect("re-encodar Header largesize");
    assert_eq!(reencoded_header, raw_header);
}

#[test]
fn bmff_roundtrip_uuid_16byte_extended_box() {
    let ext_type = ExtendedType::new(izanagi::IZANAGI_FRAGMENT_UUID);

    // Payload binário versionado simulando metadados canônicos de fragmento (sem dados pessoais/voz).
    let mut payload = Vec::new();
    payload.extend_from_slice(b"IZG1"); // magic + versão 1
    payload.extend_from_slice(&42u64.to_be_bytes()); // session_id
    payload.extend_from_slice(&7u32.to_be_bytes()); // seq
    payload.extend_from_slice(&1u32.to_be_bytes()); // run_no
    payload.extend_from_slice(&[0xAA; 32]); // digest SHA-256 simulado

    let original = Uuid::Unknown(ext_type, payload.clone());

    let mut encoded = Vec::new();
    original
        .encode(&mut encoded)
        .expect("encodar caixa estendida uuid de 16 bytes");

    let expected_len = (8 + 16 + payload.len()) as u32;
    assert_eq!(&encoded[0..4], &expected_len.to_be_bytes());
    assert_eq!(&encoded[4..8], b"uuid");
    assert_eq!(&encoded[8..24], &izanagi::IZANAGI_FRAGMENT_UUID);
    assert_eq!(&encoded[24..], payload.as_slice());

    // Round-trip direto via Uuid::decode.
    let mut slice = encoded.as_slice();
    let decoded = Uuid::decode(&mut slice).expect("decodar caixa uuid");
    assert!(slice.is_empty());
    assert_eq!(decoded, original);

    // Round-trip via enum polimórfico Any::decode.
    let mut any_slice = encoded.as_slice();
    let decoded_any = Any::decode(&mut any_slice).expect("decodar caixa uuid via Any");
    assert!(any_slice.is_empty());
    match decoded_any {
        Any::Uuid(Uuid::Unknown(decoded_ext, decoded_payload)) => {
            assert_eq!(decoded_ext, ext_type);
            assert_eq!(decoded_payload, payload);
        }
        other => panic!("esperava Any::Uuid(Uuid::Unknown(..)), recebeu {other:?}"),
    }

    // Round-trip de caixa uuid de 16 bytes com cabeçalho largesize de 64 bits.
    let largesize_total = (16 + 16 + payload.len()) as u64;
    let mut largesize_uuid = Vec::with_capacity(largesize_total as usize);
    largesize_uuid.extend_from_slice(&1u32.to_be_bytes());
    largesize_uuid.extend_from_slice(b"uuid");
    largesize_uuid.extend_from_slice(&largesize_total.to_be_bytes());
    largesize_uuid.extend_from_slice(&izanagi::IZANAGI_FRAGMENT_UUID);
    largesize_uuid.extend_from_slice(&payload);

    let mut large_slice = largesize_uuid.as_slice();
    let decoded_large = Uuid::decode(&mut large_slice).expect("decodar uuid com largesize 64-bit");
    assert!(large_slice.is_empty());
    assert_eq!(decoded_large, original);
}

#[test]
fn cargo_manifest_enforces_mvp_boundaries() {
    let manifest = include_str!("../Cargo.toml");

    for forbidden in [
        "tauri",
        "wry",
        "webview2",
        "webrtc",
        "rusty-opus",
        "prost",
        "tokio-tungstenite",
    ] {
        assert!(
            !manifest.contains(forbidden),
            "dependência proibida encontrada no Cargo.toml: {forbidden}"
        );
    }

    assert!(manifest.contains("rubato = \"=0.16.2\""));
    assert!(manifest.contains("windows = { version = \"0.58\""));
    assert!(manifest.contains("windows-core = \"0.58\""));
    assert!(manifest.contains("tokio = {") && manifest.contains("optional = true"));
    assert!(manifest.contains("reqwest = {") && manifest.contains("optional = true"));
}
