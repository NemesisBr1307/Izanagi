use izanagi_core::audio::{
    resolve_audio_capture_mode, resolve_cross_source_overlap, AdaptiveResampler, AudioCaptureMode,
    AudioMixer48k, AudioSourceKind, PacketTimingFlags, ProcessKey, ProcessSnapshotEntry,
    ProcessTreeSupervisor, ResamplerConfig, ResamplerInterpolation, AUDIO_CHANNELS,
    AUDIO_SAMPLE_RATE_HZ, DEFAULT_LIMITER_CEILING, MAX_ROOTS_PER_SOURCE, MIXER_BLOCK_FRAMES,
};
use izanagi_core::capture::{Capabilities, CapabilityProbeStatus};
use izanagi_core::engine::actor::BreakReason;
use izanagi_core::engine::clock::HNS_PER_SECOND;
use izanagi_core::engine::config::AudioMixConfig;
use izanagi_core::encode::{
    build_aac_lc_audio_specific_config, AacEncoderConfig, FourTrackAacEncoderSet,
    AAC_FRAME_SAMPLES, DEFAULT_AAC_PRIMING_SAMPLES,
};
use izanagi_core::media::{
    default_synthetic_h264_sps_pps, parse_and_verify_fragment_m4s,
    publish_sealed_five_track_segment, validate_init_segment, AudioFragmentSegmenter,
    InitSegmentConfig, VideoAssemblerConfig, VideoFragmentAssembler, SOURCE_MASK_DISCORD,
    SOURCE_MASK_GAME, SOURCE_MASK_MIC, TRACK_ID_DISCORD_AUDIO, TRACK_ID_GAME_AUDIO,
    TRACK_ID_MIC_AUDIO, TRACK_ID_MIX_AUDIO, TRACK_ID_VIDEO,
};
use izanagi_core::store::{ManagedBufferRoot, NewSessionParams, SegmentWriter, StoreIndex};
use std::f64::consts::PI;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(label: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("izanagi-b7-{label}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("criar diretório temporário de teste B7");
    dir
}

/// Gera `num_frames` quadros estéreo de senoide pura na frequência `freq_hz` e taxa `sample_rate`.
fn synth_sine_stereo(
    freq_hz: f64,
    sample_rate: f64,
    start_sample: u64,
    num_frames: usize,
    amplitude: f32,
) -> Vec<[f32; AUDIO_CHANNELS]> {
    let mut out = Vec::with_capacity(num_frames);
    let omega = 2.0 * PI * freq_hz / sample_rate;
    for i in 0..num_frames {
        let phase = omega * ((start_sample + i as u64) as f64);
        let s = (phase.sin() as f32) * amplitude;
        out.push([s, s]);
    }
    out
}

/// Calcula a magnitude normalizada (Goertzel / DFT direta) em `target_hz` no canal esquerdo.
fn tone_magnitude_at_hz(frames: &[[f32; AUDIO_CHANNELS]], sample_rate: f64, target_hz: f64) -> f64 {
    if frames.is_empty() {
        return 0.0;
    }
    let n = frames.len() as f64;
    let omega = 2.0 * PI * target_hz / sample_rate;
    let mut re = 0.0f64;
    let mut im = 0.0f64;
    for (idx, frame) in frames.iter().enumerate() {
        let x = f64::from(frame[0]);
        let angle = omega * (idx as f64);
        re += x * angle.cos();
        im -= x * angle.sin();
    }
    2.0 * (re * re + im * im).sqrt() / n
}

fn synthetic_annex_b_idr(with_param_sets: bool, tag: u8) -> Vec<u8> {
    let (sps, pps) = default_synthetic_h264_sps_pps();
    let mut out = Vec::new();
    if with_param_sets {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&sps);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&pps);
    }
    out.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, tag, 0xAA, 0xBB, 0xCC]);
    out
}

fn synthetic_annex_b_p(tag: u8) -> Vec<u8> {
    vec![0, 0, 0, 1, 0x41, 0x9A, 0x22, tag, 0x10, 0x20]
}

fn make_fake_capabilities(build_number: u32, loopback_status: CapabilityProbeStatus) -> Capabilities {
    Capabilities {
        platform: "windows-x86_64".to_string(),
        windows_build_number: Some(build_number),
        wgc_window_capture: CapabilityProbeStatus::Available,
        wgc_yellow_border_mandatory: build_number < 20_348,
        d3d11_video_processor: CapabilityProbeStatus::Available,
        media_foundation: CapabilityProbeStatus::Available,
        h264_hardware_encoders: Vec::new(),
        h264_software_available: true,
        aac_encoder_available: true,
        aac_four_instances_verified: true,
        process_audio_loopback: loopback_status,
        gpu_adapters: Vec::new(),
        notes: Vec::new(),
    }
}

#[test]
fn synthetic_tones_preserve_track_isolation_privacy_mutes_and_mix_limiter() {
    let mut mix_cfg = AudioMixConfig::default();
    mix_cfg.microphone_enabled = true;
    mix_cfg.game_gain = 1.4;
    mix_cfg.discord_gain = 1.4;
    mix_cfg.mic_gain = 1.4;

    let mut mixer = AudioMixer48k::new(AudioCaptureMode::FullThreeSources, mix_cfg.clone());
    let game_key = ProcessKey {
        pid: 1001,
        creation_time_100ns: 10_000,
    };
    let discord_key = ProcessKey {
        pid: 2002,
        creation_time_100ns: 20_000,
    };

    let mut game_all = Vec::new();
    let mut discord_all = Vec::new();
    let mut mic_all = Vec::new();
    let mut mix_all = Vec::new();

    // 40 blocos de 10 ms (400 ms) para estabilizar latência inicial da FIFO de 50 ms + sinc delay.
    let mut sample_cursor = 0u64;
    for block_idx in 0..40u64 {
        let qpc = (block_idx as i64) * 100_000;
        let g = synth_sine_stereo(440.0, 48_000.0, sample_cursor, MIXER_BLOCK_FRAMES, 0.45);
        let d = synth_sine_stereo(660.0, 48_000.0, sample_cursor, MIXER_BLOCK_FRAMES, 0.45);
        let m = synth_sine_stereo(880.0, 48_000.0, sample_cursor, MIXER_BLOCK_FRAMES, 0.45);
        sample_cursor += MIXER_BLOCK_FRAMES as u64;

        mixer
            .push_process_packet(
                AudioSourceKind::Game,
                game_key,
                AUDIO_SAMPLE_RATE_HZ,
                &g,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_process_packet(
                AudioSourceKind::Discord,
                discord_key,
                AUDIO_SAMPLE_RATE_HZ,
                &d,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_microphone_packet(
                AUDIO_SAMPLE_RATE_HZ,
                &m,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();

        let mixed = mixer.mix_next_block();
        assert_eq!(
            mixed.source_mask,
            SOURCE_MASK_GAME | SOURCE_MASK_DISCORD | SOURCE_MASK_MIC
        );
        // Após 100 ms (10 blocos), a FIFO de 50 ms já escoou o silêncio inicial de priming.
        if block_idx >= 10 {
            game_all.extend_from_slice(&mixed.game_f32);
            discord_all.extend_from_slice(&mixed.discord_f32);
            mic_all.extend_from_slice(&mixed.mic_f32);
            mix_all.extend_from_slice(&mixed.mix_f32);
        }
    }

    // Isolamento estrito de cada fonte nos seus tons distintos (440 / 660 / 880 Hz).
    assert!(tone_magnitude_at_hz(&game_all, 48_000.0, 440.0) > 0.35);
    assert!(tone_magnitude_at_hz(&game_all, 48_000.0, 660.0) < 0.01);
    assert!(tone_magnitude_at_hz(&game_all, 48_000.0, 880.0) < 0.01);

    assert!(tone_magnitude_at_hz(&discord_all, 48_000.0, 660.0) > 0.35);
    assert!(tone_magnitude_at_hz(&discord_all, 48_000.0, 440.0) < 0.01);
    assert!(tone_magnitude_at_hz(&discord_all, 48_000.0, 880.0) < 0.01);

    assert!(tone_magnitude_at_hz(&mic_all, 48_000.0, 880.0) > 0.35);
    assert!(tone_magnitude_at_hz(&mic_all, 48_000.0, 440.0) < 0.01);
    assert!(tone_magnitude_at_hz(&mic_all, 48_000.0, 660.0) < 0.01);

    // Mix contém os três tons e respeita estritamente o teto do limitador de pico (sem clipping).
    assert!(tone_magnitude_at_hz(&mix_all, 48_000.0, 440.0) > 0.20);
    assert!(tone_magnitude_at_hz(&mix_all, 48_000.0, 660.0) > 0.20);
    assert!(tone_magnitude_at_hz(&mix_all, 48_000.0, 880.0) > 0.20);
    for &[l, r] in &mix_all {
        assert!(l.abs() <= DEFAULT_LIMITER_CEILING + 1e-4);
        assert!(r.abs() <= DEFAULT_LIMITER_CEILING + 1e-4);
    }
    assert!(mixer.telemetry().limiter_peaks_clamped > 0);

    // Mutes de privacidade: mutar Discord e Microfone silencia tanto as trilhas isoladas quanto o Mix.
    mix_cfg.discord_muted = true;
    mix_cfg.mic_muted = true;
    mixer.set_mix_config(mix_cfg);

    let mut muted_discord = Vec::new();
    let mut muted_mic = Vec::new();
    let mut muted_mix = Vec::new();
    for block_idx in 40..60u64 {
        let qpc = (block_idx as i64) * 100_000;
        let g = synth_sine_stereo(440.0, 48_000.0, sample_cursor, MIXER_BLOCK_FRAMES, 0.45);
        let d = synth_sine_stereo(660.0, 48_000.0, sample_cursor, MIXER_BLOCK_FRAMES, 0.45);
        let m = synth_sine_stereo(880.0, 48_000.0, sample_cursor, MIXER_BLOCK_FRAMES, 0.45);
        sample_cursor += MIXER_BLOCK_FRAMES as u64;

        mixer
            .push_process_packet(
                AudioSourceKind::Game,
                game_key,
                AUDIO_SAMPLE_RATE_HZ,
                &g,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_process_packet(
                AudioSourceKind::Discord,
                discord_key,
                AUDIO_SAMPLE_RATE_HZ,
                &d,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_microphone_packet(
                AUDIO_SAMPLE_RATE_HZ,
                &m,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();

        let mixed = mixer.mix_next_block();
        muted_discord.extend_from_slice(&mixed.discord_f32);
        muted_mic.extend_from_slice(&mixed.mic_f32);
        muted_mix.extend_from_slice(&mixed.mix_f32);
    }

    assert!(muted_discord.iter().all(|&[l, r]| l == 0.0 && r == 0.0));
    assert!(muted_mic.iter().all(|&[l, r]| l == 0.0 && r == 0.0));
    assert!(tone_magnitude_at_hz(&muted_mix, 48_000.0, 440.0) > 0.30);
    assert!(tone_magnitude_at_hz(&muted_mix, 48_000.0, 660.0) < 0.01);
    assert!(tone_magnitude_at_hz(&muted_mix, 48_000.0, 880.0) < 0.01);
}

#[test]
fn adaptive_resampler_converges_under_plus_minus_300ppm_drift_without_underrun() {
    // Valida deriva extrema +300 ppm (relógio rápido), -300 ppm (relógio lento) e 44.1 kHz -> 48 kHz
    // com jitter de entrega, garantindo ZERO underruns nos blocos fixos de 480 amostras.
    for &(input_rate, drift_ppm, interp) in &[
        (48_000u32, 300.0f64, ResamplerInterpolation::Linear),
        (48_000u32, -300.0f64, ResamplerInterpolation::Linear),
        (44_100u32, 150.0f64, ResamplerInterpolation::Cubic),
        (44_100u32, -150.0f64, ResamplerInterpolation::Linear),
    ] {
        let mut cfg = ResamplerConfig::for_input_rate(input_rate);
        cfg.interpolation = interp;
        let mut resampler = AdaptiveResampler::new(cfg).expect("construir resampler");
        assert!(resampler.output_delay_frames() > 0);
        assert!(resampler.total_nominal_delay_frames() > 2_400);

        let actual_in_rate = f64::from(input_rate) * (1.0 + drift_ppm * 1e-6);
        let mut out_block = [[0.0f32; AUDIO_CHANNELS]; MIXER_BLOCK_FRAMES];
        let mut emitted_in_frames_total = 0u64;
        let mut produced_frac = 0.0f64;

        // 25 segundos = 2.500 blocos fixos de 480 amostras (10 ms cada).
        for tick in 0..2_500u64 {
            let t_sec = ((tick + 1) as f64) * 0.010;
            // Jitter determinístico de ±1,5 ms na entrega do pacote WASAPI.
            let jitter_frames = match tick % 4 {
                0 => 18.0,
                1 => -18.0,
                2 => 9.0,
                _ => -9.0,
            };
            let target_total = (actual_in_rate * t_sec + jitter_frames).max(0.0);
            let to_push = (target_total - produced_frac).round().max(0.0) as usize;
            if to_push > 0 {
                let pkt = synth_sine_stereo(
                    440.0,
                    actual_in_rate,
                    emitted_in_frames_total,
                    to_push,
                    0.5,
                );
                emitted_in_frames_total += to_push as u64;
                produced_frac += to_push as f64;
                // Carimbo QPC em 100 ns correspondente ao tempo real da entrega.
                let qpc_100ns = ((tick + 1) as i64) * 100_000;
                resampler
                    .push_stereo_packet(&pkt, Some(qpc_100ns), PacketTimingFlags::default())
                    .expect("push pacote com drift");
            }

            let pull = resampler.pull_block(&mut out_block);
            assert_eq!(pull.frames_written, MIXER_BLOCK_FRAMES);
            assert!(
                !pull.had_underrun,
                "underrun inesperado no tick {tick} (rate={input_rate}, drift={drift_ppm} ppm)"
            );
        }

        let stats = resampler.stats();
        assert_eq!(
            stats.underrun_blocks, 0,
            "zero underruns exigido (rate={input_rate}, drift={drift_ppm} ppm)"
        );
        assert_eq!(stats.underrun_frames, 0);
        assert_eq!(stats.overflow_dropped_frames, 0);
        assert!(
            (stats.current_occupancy_ms - 50.0).abs() < 12.0,
            "ocupação deve convergir em torno de 50 ms (rate={input_rate}, drift={drift_ppm} ppm, occ={:.2} ms)",
            stats.current_occupancy_ms
        );

        // Correção aplicada deve ter sinal oposto ao drift da entrada (entrada rápida => razão reduzida).
        let expected_corr = -drift_ppm;
        assert!(
            (stats.applied_correction_ppm - expected_corr).abs() < 45.0,
            "PI + slope devem convergir para ~{expected_corr} ppm (obteve {:.2} ppm)",
            stats.applied_correction_ppm
        );
    }

    // Confirma que 9 instâncias estéreo simultâneas (4 Jogo + 4 Discord + 1 Mic) instanciam leve.
    let instances: Vec<AdaptiveResampler> = (0..9)
        .map(|i| {
            let rate = if i % 2 == 0 { 48_000 } else { 44_100 };
            AdaptiveResampler::new(ResamplerConfig::for_input_rate(rate))
                .expect("instanciar resampler dentro do orçamento de 9 instâncias")
        })
        .collect();
    assert_eq!(instances.len(), 9);
}

#[test]
fn process_loopback_idle_freezes_pi_integrator_without_saturating_at_plus_300ppm() {
    let mut resampler =
        AdaptiveResampler::new(ResamplerConfig::for_input_rate(AUDIO_SAMPLE_RATE_HZ))
            .expect("criar resampler");
    let mut out_block = [[0.0f32; AUDIO_CHANNELS]; MIXER_BLOCK_FRAMES];
    let mut cursor = 0u64;

    // Fase 1: 3 segundos de áudio ativo normal a 48 kHz (0 ppm).
    for tick in 0..300u64 {
        let pkt = synth_sine_stereo(440.0, 48_000.0, cursor, MIXER_BLOCK_FRAMES, 0.5);
        cursor += MIXER_BLOCK_FRAMES as u64;
        resampler
            .push_stereo_packet(
                &pkt,
                Some(((tick + 1) as i64) * 100_000),
                PacketTimingFlags::default(),
            )
            .unwrap();
        let pull = resampler.pull_block(&mut out_block);
        assert!(!pull.had_underrun);
    }

    // Fase 2: 30 segundos de ociosidade total do cliente Process Loopback (`GetNextPacketSize == 0`,
    // 0 pacotes entregues enquanto o mixer segue retirando 480 amostras a cada 10 ms).
    resampler.notify_idle();
    for _ in 0..3_000u64 {
        let pull = resampler.pull_block(&mut out_block);
        assert!(
            !pull.had_underrun,
            "silêncio ocioso em Process Loopback não deve contar como underrun de glitch"
        );
    }

    let idle_stats = resampler.stats();
    assert!(idle_stats.is_idle);
    assert_eq!(
        idle_stats.pi_integral_ms_s, 0.0,
        "integrador PI deve permanecer congelado/zerado durante ociosidade"
    );
    assert!(
        idle_stats.applied_correction_ppm.abs() < 25.0,
        "correção PI NÃO pode saturar em +300 ppm durante ociosidade (obteve {:.2} ppm)",
        idle_stats.applied_correction_ppm
    );
    assert!(idle_stats.idle_freeze_events >= 1);

    // Fase 3: áudio volta repentinamente após 30 s ocioso — deve re-primar sem underrun e manter
    // pitch exato (sem 7,5 s de distorção de rampa saindo de +300 ppm).
    let mut resumed_audio = Vec::new();
    for tick in 0..100u64 {
        let pkt = synth_sine_stereo(440.0, 48_000.0, cursor, MIXER_BLOCK_FRAMES, 0.5);
        cursor += MIXER_BLOCK_FRAMES as u64;
        resampler
            .push_stereo_packet(
                &pkt,
                Some(((3_301 + tick) as i64) * 100_000),
                PacketTimingFlags::default(),
            )
            .unwrap();
        let pull = resampler.pull_block(&mut out_block);
        assert!(!pull.had_underrun, "zero underruns na retomada após idle");
        if tick >= 10 {
            resumed_audio.extend_from_slice(&out_block);
        }
    }

    let resumed_stats = resampler.stats();
    assert!(!resumed_stats.is_idle);
    assert!(
        resumed_stats.applied_correction_ppm.abs() < 30.0,
        "razão na retomada deve continuar limpa (obteve {:.2} ppm)",
        resumed_stats.applied_correction_ppm
    );
    assert!(
        tone_magnitude_at_hz(&resumed_audio, 48_000.0, 440.0) > 0.35,
        "tom 440 Hz retomado após ociosidade deve manter frequência fiel"
    );
}

#[test]
fn process_tree_supervisor_retains_two_orphaned_siblings_caps_four_roots_and_mutes_overlap() {
    let launcher = ProcessKey {
        pid: 100,
        creation_time_100ns: 1_000,
    };
    let sib_a = ProcessKey {
        pid: 101,
        creation_time_100ns: 1_050,
    };
    let sib_b = ProcessKey {
        pid: 102,
        creation_time_100ns: 1_060,
    };
    // Processo não relacionado com o MESMO nome de executável — jamais pode ser anexado!
    let unrelated_same_name = ProcessKey {
        pid: 999,
        creation_time_100ns: 500,
    };

    let snap_with_launcher = vec![
        ProcessSnapshotEntry {
            key: launcher,
            parent_pid: 4,
            exe_key: "C:\\Games\\Launcher.exe".to_string(),
        },
        ProcessSnapshotEntry {
            key: sib_a,
            parent_pid: launcher.pid,
            exe_key: "C:\\Games\\GameWorker.exe".to_string(),
        },
        ProcessSnapshotEntry {
            key: sib_b,
            parent_pid: launcher.pid,
            exe_key: "C:\\Games\\GameWorker.exe".to_string(),
        },
        ProcessSnapshotEntry {
            key: unrelated_same_name,
            parent_pid: 4,
            exe_key: "C:\\Games\\GameWorker.exe".to_string(),
        },
    ];

    let mut game_sup = ProcessTreeSupervisor::new(AudioSourceKind::Game);
    let plan1 = game_sup.reconcile(&snap_with_launcher, &[launcher]);
    // Enquanto o launcher vive, deduplica os dois filhos sob a única raiz do launcher.
    assert_eq!(plan1.active_roots, vec![launcher]);
    assert!(plan1.covered_pids.contains(&sib_a.pid));
    assert!(plan1.covered_pids.contains(&sib_b.pid));
    assert!(!plan1.covered_pids.contains(&unrelated_same_name.pid));

    // Launcher sai e seu PID 100 é reciclado por outro processo completamente diferente!
    let recycled_pid_100 = ProcessKey {
        pid: 100,
        creation_time_100ns: 9_999,
    };
    let snap_after_launcher_exit = vec![
        ProcessSnapshotEntry {
            key: recycled_pid_100,
            parent_pid: 4,
            exe_key: "C:\\Windows\\notepad.exe".to_string(),
        },
        ProcessSnapshotEntry {
            key: sib_a,
            parent_pid: 100, // pai original saiu
            exe_key: "C:\\Games\\GameWorker.exe".to_string(),
        },
        ProcessSnapshotEntry {
            key: sib_b,
            parent_pid: 100,
            exe_key: "C:\\Games\\GameWorker.exe".to_string(),
        },
        ProcessSnapshotEntry {
            key: unrelated_same_name,
            parent_pid: 4,
            exe_key: "C:\\Games\\GameWorker.exe".to_string(),
        },
    ];

    // Mesmo com o launcher morto (âncora original não bate com creation_time reciclado),
    // os DOIS irmãos órfãos permanecem ativos, e o processo alheio de mesmo nome continua excluído!
    let plan2 = game_sup.reconcile(&snap_after_launcher_exit, &[launcher]);
    assert_eq!(plan2.active_roots, vec![sib_a, sib_b]);
    assert_eq!(plan2.to_stop, vec![launcher]);
    assert_eq!(plan2.to_start, vec![sib_a, sib_b]);
    assert_eq!(plan2.orphaned_siblings_retained, 2);
    assert!(!plan2.covered_pids.contains(&unrelated_same_name.pid));
    assert!(!plan2.active_roots.contains(&recycled_pid_100));

    // Testa teto de 4 raízes por fonte com aviso de excesso.
    let mut six_roots = Vec::new();
    let mut six_snap = Vec::new();
    for i in 0..6u32 {
        let key = ProcessKey {
            pid: 3000 + i,
            creation_time_100ns: 7_000 + u64::from(i),
        };
        six_roots.push(key);
        six_snap.push(ProcessSnapshotEntry {
            key,
            parent_pid: 4,
            exe_key: format!("C:\\Discord\\Discord{i}.exe"),
        });
    }
    let mut discord_sup = ProcessTreeSupervisor::new(AudioSourceKind::Discord);
    let capped_plan = discord_sup.reconcile(&six_snap, &six_roots);
    assert_eq!(capped_plan.active_roots.len(), MAX_ROOTS_PER_SOURCE);
    assert_eq!(capped_plan.excess_roots_truncated, 2);

    // Testa sobreposição entre árvores Jogo e Discord -> raiz ambígua do Discord é silenciada.
    let shared_child = ProcessKey {
        pid: 105,
        creation_time_100ns: 1_200,
    };
    let overlap_snap = vec![
        ProcessSnapshotEntry {
            key: sib_a,
            parent_pid: 4,
            exe_key: "C:\\Games\\GameWorker.exe".to_string(),
        },
        ProcessSnapshotEntry {
            key: shared_child,
            parent_pid: sib_a.pid,
            exe_key: "C:\\Discord\\OverlayHelper.exe".to_string(),
        },
    ];
    let mut g_sup = ProcessTreeSupervisor::new(AudioSourceKind::Game);
    let mut d_sup = ProcessTreeSupervisor::new(AudioSourceKind::Discord);
    let g_plan = g_sup.reconcile(&overlap_snap, &[sib_a]);
    let d_plan = d_sup.reconcile(&overlap_snap, &[shared_child]);

    let overlap = resolve_cross_source_overlap(&g_plan, &d_plan, &overlap_snap);
    assert_eq!(overlap.overlapping_pids, vec![shared_child.pid]);
    assert_eq!(overlap.silenced_discord_roots, vec![shared_child]);

    // Confirma que o mixer silencia a raiz ambígua do Discord quando a resolução é aplicada.
    let mut mixer = AudioMixer48k::new(AudioCaptureMode::FullThreeSources, AudioMixConfig::default());
    mixer.apply_overlap_resolution(&overlap);
    let tone = synth_sine_stereo(660.0, 48_000.0, 0, MIXER_BLOCK_FRAMES, 0.5);
    for t in 0..15u64 {
        mixer
            .push_process_packet(
                AudioSourceKind::Discord,
                shared_child,
                AUDIO_SAMPLE_RATE_HZ,
                &tone,
                Some((t as i64) * 100_000),
                PacketTimingFlags::default(),
            )
            .unwrap();
        let blk = mixer.mix_next_block();
        assert!(blk.discord_f32.iter().all(|&[l, r]| l == 0.0 && r == 0.0));
        assert_eq!(blk.source_mask & SOURCE_MASK_DISCORD, 0);
    }
}

#[test]
fn windows_10_below_20348_degrades_to_video_and_mic_only_without_global_loopback() {
    // Windows 10 22H2 (build 19045) fica abaixo do mínimo 20348 para Application Loopback por PID.
    let win10_caps = make_fake_capabilities(
        19_045,
        CapabilityProbeStatus::Reduced {
            reason: "build 19045 sem Application Loopback".to_string(),
        },
    );
    let mode = resolve_audio_capture_mode(&win10_caps);
    assert!(!mode.supports_process_loopback());
    assert!(matches!(
        mode,
        AudioCaptureMode::ReducedVideoAndMicOnly { .. }
    ));

    // Mesmo que alguém tente injetar pacotes de Jogo/Discord no modo reduzido, eles são ignorados
    // (sem jamais simular isolamento usando mix global); apenas o microfone habilitado entra.
    let mut mix_cfg = AudioMixConfig::default();
    mix_cfg.microphone_enabled = true;
    let mut mixer = AudioMixer48k::new(mode, mix_cfg);

    let fake_game = ProcessKey {
        pid: 4000,
        creation_time_100ns: 1,
    };
    let mut mic_out = Vec::new();
    let mut game_out = Vec::new();
    for tick in 0..20u64 {
        let g = synth_sine_stereo(440.0, 48_000.0, tick * 480, MIXER_BLOCK_FRAMES, 0.5);
        let m = synth_sine_stereo(880.0, 48_000.0, tick * 480, MIXER_BLOCK_FRAMES, 0.5);
        mixer
            .push_process_packet(
                AudioSourceKind::Game,
                fake_game,
                AUDIO_SAMPLE_RATE_HZ,
                &g,
                Some((tick as i64) * 100_000),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_microphone_packet(
                AUDIO_SAMPLE_RATE_HZ,
                &m,
                Some((tick as i64) * 100_000),
                PacketTimingFlags::default(),
            )
            .unwrap();
        let blk = mixer.mix_next_block();
        assert_eq!(blk.source_mask, SOURCE_MASK_MIC);
        if tick >= 8 {
            game_out.extend_from_slice(&blk.game_f32);
            mic_out.extend_from_slice(&blk.mic_f32);
        }
    }

    assert!(game_out.iter().all(|&[l, r]| l == 0.0 && r == 0.0));
    assert!(tone_magnitude_at_hz(&mic_out, 48_000.0, 880.0) > 0.35);

    // Sem microfone disponível: mantém as 4 trilhas silenciosas contínuas com source_mask = 0.
    mixer.set_mic_available(false);
    let silent_blk = mixer.mix_next_block();
    assert_eq!(silent_blk.source_mask, 0);
    assert!(silent_blk.mic_f32.iter().all(|&[l, r]| l == 0.0 && r == 0.0));
    assert!(silent_blk.mix_f32.iter().all(|&[l, r]| l == 0.0 && r == 0.0));
}

#[test]
fn end_to_end_four_track_aac_and_video_publish_verified_five_track_m4s_with_pause_and_priming() {
    let temp_dir = make_temp_dir("five-track-e2e");
    let db_path = temp_dir.join("index.sqlite");
    let managed_root = ManagedBufferRoot::initialize(&temp_dir, Some("b7-audio-ring"))
        .expect("criar raiz gerenciada");
    let mut index = StoreIndex::open(&db_path).expect("abrir StoreIndex");
    let writer = SegmentWriter::new();

    let mut mix_cfg = AudioMixConfig::default();
    mix_cfg.microphone_enabled = true;
    let mut mixer = AudioMixer48k::new(AudioCaptureMode::FullThreeSources, mix_cfg);
    let mut encoders = FourTrackAacEncoderSet::new_synthetic(
        AacEncoderConfig::default(),
        DEFAULT_AAC_PRIMING_SAMPLES,
    )
    .expect("criar 4 encoders AAC sintéticos");
    assert_eq!(
        encoders.audio_specific_config(),
        build_aac_lc_audio_specific_config(48_000, 2).unwrap().as_slice()
    );

    // Sessão legada de 5 s com áudio e pausas.
    let mut legacy = VideoAssemblerConfig::new(1920, 1080, 60);
    legacy.target_segment_duration_ms = 5_000;
    let mut video_asm = VideoFragmentAssembler::new(legacy);
    let mut audio_seg = AudioFragmentSegmenter::new();

    let game_key = ProcessKey {
        pid: 5001,
        creation_time_100ns: 100,
    };
    let discord_key = ProcessKey {
        pid: 5002,
        creation_time_100ns: 200,
    };

    let start_utc = 1_736_000_000_000i64;
    let mut session_id: Option<i64> = None;
    let mut config_hash: Option<[u8; 32]> = None;
    let mut published = Vec::new();
    let mut audio_cursor = 0u64;

    // Run 1: 7,0 segundos contínuos (gera seg1 = 0..5s em rotação contínua + seg2 = 5..7s drenado na pausa).
    // 7,0 s = 700 blocos de áudio de 10 ms e 420 quadros de vídeo a 60 fps.
    let mut video_frame = 0u64;
    for audio_tick in 0..700u64 {
        let qpc_100ns = ((audio_tick + 1) as i64) * 100_000;
        let g = synth_sine_stereo(440.0, 48_000.0, audio_cursor, MIXER_BLOCK_FRAMES, 0.4);
        let d = synth_sine_stereo(660.0, 48_000.0, audio_cursor, MIXER_BLOCK_FRAMES, 0.4);
        let m = synth_sine_stereo(880.0, 48_000.0, audio_cursor, MIXER_BLOCK_FRAMES, 0.4);
        audio_cursor += MIXER_BLOCK_FRAMES as u64;

        mixer
            .push_process_packet(
                AudioSourceKind::Game,
                game_key,
                AUDIO_SAMPLE_RATE_HZ,
                &g,
                Some(qpc_100ns),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_process_packet(
                AudioSourceKind::Discord,
                discord_key,
                AUDIO_SAMPLE_RATE_HZ,
                &d,
                Some(qpc_100ns),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_microphone_packet(
                AUDIO_SAMPLE_RATE_HZ,
                &m,
                Some(qpc_100ns),
                PacketTimingFlags::default(),
            )
            .unwrap();

        let block = mixer.mix_next_block();
        let encoded_batch = encoders.encode_mixed_block(&block).unwrap();
        audio_seg.push_encoded_batch(encoded_batch).unwrap();

        // Emite quadros de vídeo correspondentes até o tempo atual do áudio (`audio_tick * 10 ms`).
        let target_ms = (audio_tick + 1) * 10;
        while (video_frame * 1_000) / 60 < target_ms {
            let pts_90k = video_frame * 1_500;
            let utc = start_utc + ((video_frame * 1_000) / 60) as i64;
            let need_idr = video_asm.should_request_idr(pts_90k);
            let pkt = if need_idr {
                synthetic_annex_b_idr(video_frame == 0, (video_frame & 0xFF) as u8)
            } else {
                synthetic_annex_b_p((video_frame & 0xFF) as u8)
            };
            let maybe_sealed = video_asm.push_annex_b_packet(&pkt, pts_90k, utc).unwrap();

            if let Some(init_cfg) = video_asm.take_pending_init_config() {
                let hash_bytes = init_cfg.compute_config_hash_bytes();
                let hash_hex = init_cfg.compute_config_hash_hex();
                let game = index.upsert_game("b7game.exe", "B7 Test Game").unwrap();
                let session = index
                    .create_session(&NewSessionParams {
                        game_id: game.game_id,
                        root_path: managed_root.dir_string(),
                        init_path: "pending/init.mp4".to_string(),
                        init_bytes: 0,
                        started_utc_ms: start_utc,
                        qpc_origin: 0,
                        qpc_frequency: HNS_PER_SECOND,
                        width: init_cfg.width,
                        height: init_cfg.height,
                        config_hash: hash_hex,
                    })
                    .unwrap();
                let written_init = writer
                    .write_session_init(&mut index, session.session_id, &managed_root, &init_cfg)
                    .unwrap();
                let init_disk = fs::read(&written_init.abs_path).unwrap();
                let parsed_init = validate_init_segment(&init_disk).unwrap();
                assert_eq!(parsed_init.esds_count, 4);
                session_id = Some(session.session_id);
                config_hash = Some(hash_bytes);
            }

            if let Some(sealed) = maybe_sealed {
                let pub_seg = publish_sealed_five_track_segment(
                    &writer,
                    &mut index,
                    &managed_root,
                    session_id.unwrap(),
                    &sealed,
                    &mut audio_seg,
                    false,
                    mixer.current_source_mask(),
                    config_hash.unwrap(),
                    Vec::new(),
                    Vec::new(),
                )
                .expect("publicar seg1 de 5 trilhas");
                published.push(pub_seg);
            }
            video_frame += 1;
        }
    }

    // Pausa `Paused(A)`: drena os 4 encoders AAC e sela seg2 (final do run_no = 1).
    let drained_run1 = encoders.drain_all().unwrap();
    audio_seg.push_encoded_batch(drained_run1).unwrap();
    let seg2_sealed = video_asm
        .notify_resume_from_pause(BreakReason::Focus)
        .unwrap()
        .expect("seg2 selado na pausa");
    let seg2_pub = publish_sealed_five_track_segment(
        &writer,
        &mut index,
        &managed_root,
        session_id.unwrap(),
        &seg2_sealed,
        &mut audio_seg,
        true,
        mixer.current_source_mask(),
        config_hash.unwrap(),
        Vec::new(),
        Vec::new(),
    )
    .expect("publicar seg2 drenado na pausa");
    published.push(seg2_pub);

    // Retomada após pausa de 3 segundos em `t = 10,0 s` (`run_no = 2`).
    let resume_rel_100ns = 10 * HNS_PER_SECOND;
    mixer.resume_run(2, resume_rel_100ns);
    encoders.reset_all_for_new_run().unwrap();

    // Run 2: 2,0 segundos (200 blocos de áudio + 120 quadros de vídeo a partir de t = 10,0 s).
    let mut run2_vframe = 0u64;
    for tick in 0..200u64 {
        let qpc_100ns = resume_rel_100ns + ((tick + 1) as i64) * 100_000;
        let g = synth_sine_stereo(440.0, 48_000.0, audio_cursor, MIXER_BLOCK_FRAMES, 0.4);
        let d = synth_sine_stereo(660.0, 48_000.0, audio_cursor, MIXER_BLOCK_FRAMES, 0.4);
        let m = synth_sine_stereo(880.0, 48_000.0, audio_cursor, MIXER_BLOCK_FRAMES, 0.4);
        audio_cursor += MIXER_BLOCK_FRAMES as u64;

        mixer
            .push_process_packet(
                AudioSourceKind::Game,
                game_key,
                AUDIO_SAMPLE_RATE_HZ,
                &g,
                Some(qpc_100ns),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_process_packet(
                AudioSourceKind::Discord,
                discord_key,
                AUDIO_SAMPLE_RATE_HZ,
                &d,
                Some(qpc_100ns),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_microphone_packet(
                AUDIO_SAMPLE_RATE_HZ,
                &m,
                Some(qpc_100ns),
                PacketTimingFlags::default(),
            )
            .unwrap();

        let block = mixer.mix_next_block();
        assert_eq!(block.run_no, 2);
        let batch = encoders.encode_mixed_block(&block).unwrap();
        audio_seg.push_encoded_batch(batch).unwrap();

        let target_ms = (tick + 1) * 10;
        while (run2_vframe * 1_000) / 60 < target_ms {
            let pts_90k = 900_000 + run2_vframe * 1_500; // 10,0 s = 900_000 ticks @ 90 kHz
            let utc = start_utc + 10_000 + ((run2_vframe * 1_000) / 60) as i64;
            let pkt = if run2_vframe == 0 {
                synthetic_annex_b_idr(false, 0x77)
            } else {
                synthetic_annex_b_p((run2_vframe & 0xFF) as u8)
            };
            assert!(video_asm.push_annex_b_packet(&pkt, pts_90k, utc).unwrap().is_none());
            run2_vframe += 1;
        }
    }

    let drained_run2 = encoders.drain_all().unwrap();
    audio_seg.push_encoded_batch(drained_run2).unwrap();
    let seg3_sealed = video_asm.flush_open_segment().unwrap().expect("seg3 selado");
    let seg3_pub = publish_sealed_five_track_segment(
        &writer,
        &mut index,
        &managed_root,
        session_id.unwrap(),
        &seg3_sealed,
        &mut audio_seg,
        true,
        mixer.current_source_mask(),
        config_hash.unwrap(),
        Vec::new(),
        Vec::new(),
    )
    .expect("publicar seg3 (run_no=2)");
    published.push(seg3_pub);

    assert_eq!(published.len(), 3);
    assert_eq!(audio_seg.queued_packets_per_track(), [0, 0, 0, 0]);

    // Valida no disco todos os 3 fragmentos `.m4s`: 5 trilhas, priming, continuidade sem priming repetido e pausa.
    let expected_track_ids = vec![
        TRACK_ID_VIDEO,
        TRACK_ID_GAME_AUDIO,
        TRACK_ID_DISCORD_AUDIO,
        TRACK_ID_MIC_AUDIO,
        TRACK_ID_MIX_AUDIO,
    ];

    let mut verified_segs = Vec::new();
    for seg in &published {
        let raw = fs::read(&seg.abs_path).unwrap();
        let v = parse_and_verify_fragment_m4s(&raw).expect("verificar .m4s de 5 trilhas");
        let tids: Vec<u32> = v.tracks.iter().map(|t| t.track_id).collect();
        assert_eq!(tids, expected_track_ids);
        assert_eq!(v.metadata.source_mask, 7);
        verified_segs.push(v);
    }

    // Seg 1 (início do run 1): priming MDCT = 1024 em todas as 4 trilhas, end_samples = 0.
    assert_eq!(verified_segs[0].metadata.run_no, 1);
    assert_eq!(
        verified_segs[0].metadata.audio_trims.game.start_samples,
        DEFAULT_AAC_PRIMING_SAMPLES
    );
    assert_eq!(
        verified_segs[0].metadata.audio_trims.mix.start_samples,
        DEFAULT_AAC_PRIMING_SAMPLES
    );
    assert_eq!(verified_segs[0].metadata.audio_trims.mix.end_samples, 0);

    // Seg 2 (continuação do run 1 + drain na pausa): start_samples = 0 (sem repetir priming!),
    // continuidade exata de base_media_decode_time sem duplicação nem lacuna de unidades AAC!
    assert_eq!(verified_segs[1].metadata.run_no, 1);
    assert_eq!(verified_segs[1].metadata.audio_trims.game.start_samples, 0);
    assert_eq!(verified_segs[1].metadata.audio_trims.mix.start_samples, 0);
    assert!(verified_segs[1].metadata.audio_trims.mix.end_samples > 0);

    let seg1_game = verified_segs[0]
        .tracks
        .iter()
        .find(|t| t.track_id == TRACK_ID_GAME_AUDIO)
        .unwrap();
    let seg2_game = verified_segs[1]
        .tracks
        .iter()
        .find(|t| t.track_id == TRACK_ID_GAME_AUDIO)
        .unwrap();
    assert_eq!(
        seg1_game.base_media_decode_time
            + u64::from(seg1_game.sample_count) * u64::from(AAC_FRAME_SAMPLES),
        seg2_game.base_media_decode_time,
        "cada unidade AAC deve ser atribuída a exatamente um fragmento sem lacuna ou sobreposição"
    );

    // Seg 3 (run_no = 2 pós-pausa Focus): novo priming MDCT = 1024 e PTS alinhado a t = 10,0 s (480_000).
    assert_eq!(verified_segs[2].metadata.run_no, 2);
    assert_eq!(verified_segs[2].metadata.break_reason, BreakReason::Focus);
    assert_eq!(
        verified_segs[2].metadata.audio_trims.mix.start_samples,
        DEFAULT_AAC_PRIMING_SAMPLES
    );
    let seg3_mix = verified_segs[2]
        .tracks
        .iter()
        .find(|t| t.track_id == TRACK_ID_MIX_AUDIO)
        .unwrap();
    assert_eq!(seg3_mix.base_media_decode_time, 480_000);

    drop(index);
    let _ = fs::remove_dir_all(&temp_dir);
}

#[cfg(windows)]
#[test]
#[ignore = "Requer 4 instâncias reais do encoder AAC Media Foundation no Windows (validação isolada B10)"]
fn windows_four_mf_aac_encoders_encode_tones_to_verified_five_track_m4s() {
    use izanagi_core::encode::MfAacEncoder;

    let mut encoders = FourTrackAacEncoderSet::<MfAacEncoder>::new_windows(AacEncoderConfig::default())
        .expect("ativar 4 instâncias independentes de IMFTransform AAC-LC");
    assert!(encoders.audio_specific_config().len() >= 2);

    let mut mix_cfg = AudioMixConfig::default();
    mix_cfg.microphone_enabled = true;
    let mut mixer = AudioMixer48k::new(AudioCaptureMode::FullThreeSources, mix_cfg);
    let mut audio_seg = AudioFragmentSegmenter::new();
    let mut video_asm = VideoFragmentAssembler::new(VideoAssemblerConfig::new(1280, 720, 60));

    let game_key = ProcessKey {
        pid: 7001,
        creation_time_100ns: 1,
    };
    let discord_key = ProcessKey {
        pid: 7002,
        creation_time_100ns: 2,
    };

    // 1 segundo de tons 440 / 660 / 880 Hz -> 4 encoders AAC reais do Windows Media Foundation.
    for tick in 0..100u64 {
        let base = tick * MIXER_BLOCK_FRAMES as u64;
        let qpc = ((tick + 1) as i64) * 100_000;
        let g = synth_sine_stereo(440.0, 48_000.0, base, MIXER_BLOCK_FRAMES, 0.4);
        let d = synth_sine_stereo(660.0, 48_000.0, base, MIXER_BLOCK_FRAMES, 0.4);
        let m = synth_sine_stereo(880.0, 48_000.0, base, MIXER_BLOCK_FRAMES, 0.4);
        mixer
            .push_process_packet(
                AudioSourceKind::Game,
                game_key,
                AUDIO_SAMPLE_RATE_HZ,
                &g,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_process_packet(
                AudioSourceKind::Discord,
                discord_key,
                AUDIO_SAMPLE_RATE_HZ,
                &d,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();
        mixer
            .push_microphone_packet(
                AUDIO_SAMPLE_RATE_HZ,
                &m,
                Some(qpc),
                PacketTimingFlags::default(),
            )
            .unwrap();

        let blk = mixer.mix_next_block();
        let batch = encoders.encode_mixed_block(&blk).expect("codificar AAC real");
        audio_seg.push_encoded_batch(batch).unwrap();
    }

    let drained = encoders.drain_all().expect("drain 4 encoders AAC reais");
    audio_seg.push_encoded_batch(drained).unwrap();

    // Monta um segmento de vídeo de 1 s + 4 trilhas AAC reais e verifica init.mp4 + .m4s.
    let idr = synthetic_annex_b_idr(true, 0x01);
    let p = synthetic_annex_b_p(0x02);
    video_asm.push_annex_b_packet(&idr, 0, 1_736_100_000_000).unwrap();
    video_asm
        .push_annex_b_packet(&p, 90_000, 1_736_100_001_000)
        .unwrap();
    let sealed = video_asm.flush_open_segment().unwrap().unwrap();
    let (audio_tracks, trims) = audio_seg.take_tracks_for_video_segment(&sealed, true);
    assert_eq!(audio_tracks.len(), 4);
    for trk in &audio_tracks {
        assert!(
            trk.samples.len() >= 40,
            "trilha {} deve conter ~46 unidades AAC reais de 1024 amostras",
            trk.track_id
        );
    }
    assert_eq!(trims.mix.start_samples, DEFAULT_AAC_PRIMING_SAMPLES);

    let init_cfg = InitSegmentConfig {
        width: 1280,
        height: 720,
        sps: default_synthetic_h264_sps_pps().0,
        pps: default_synthetic_h264_sps_pps().1,
        aac_audio_specific_config: encoders.audio_specific_config().to_vec(),
        aac_bitrate_bps: 128_000,
    };
    let init_bytes = izanagi_core::media::build_init_segment(&init_cfg).expect("gerar init.mp4 real");
    assert_eq!(validate_init_segment(&init_bytes).unwrap().esds_count, 4);
}

#[cfg(windows)]
#[test]
#[ignore = "Requer WASAPI Process Loopback / eCapture real no Windows 11 (validação isolada B10)"]
fn windows_wasapi_process_loopback_and_mic_probe() {
    use izanagi_core::audio::{activate_process_loopback_client, list_microphone_devices};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let caps = izanagi_core::probe_capabilities();
    let mode = resolve_audio_capture_mode(&caps);
    if mode.supports_process_loopback() {
        let client = activate_process_loopback_client(std::process::id())
            .expect("ativar Process Loopback para o próprio PID no Windows 11");
        drop(client);
    }

    // Enumeração de endpoints eCapture não deve abortar mesmo sem microfone plugado.
    let _devices = list_microphone_devices();
}
