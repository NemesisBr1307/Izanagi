//! Uma geração WGC por período contínuo de foco. Apenas o assembler e o ID
//! persistem entre períodos. Nunca reutilizar uma textura de outra geração.
use super::export_ops::{
    finalize_save_last_with_open_tail, select_ready_segment_ids_for_save_last,
};
use super::runtime::RuntimeControlBridge;
use super::*;
use crate::{
    audio::{microphone::*, mixer::AudioMixer48k, process_loopback::*},
    capture::*,
    encode::aac::*,
    media::samples::*,
    store::*,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug)]
pub(super) struct WindowInterrupted;
impl std::fmt::Display for WindowInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Janela temporariamente indisponível")
    }
}
impl std::error::Error for WindowInterrupted {}

struct Source {
    supervisor: ProcessTreeSupervisor,
    clients: ProcessLoopbackPool,
}
impl Source {
    fn new(kind: AudioSourceKind) -> Self {
        Self {
            supervisor: ProcessTreeSupervisor::new(kind),
            clients: ProcessLoopbackPool::new(kind),
        }
    }
    fn sync(
        &mut self,
        snapshot: &[ProcessSnapshotEntry],
        roots: &[ProcessKey],
        mixer: &mut AudioMixer48k,
    ) -> ReconcilePlan {
        let plan = self.supervisor.reconcile(snapshot, roots);
        for &key in &plan.to_stop {
            mixer.remove_process_client(plan.source, key);
        }
        self.clients.sync_roots(&plan.to_stop, &plan.to_start);
        plan
    }
    fn pump(&self, mixer: &mut AudioMixer48k) -> Result<()> {
        for key in self.clients.active_keys() {
            for ev in self.clients.drain_client_events(key) {
                mixer.push_process_event(self.clients.source(), key, ev)?;
            }
        }
        Ok(())
    }
}

struct Sound {
    sources: [Source; 2],
    mic: MicrophoneCapturer,
    mixer: AudioMixer48k,
    enc: FourTrackAacEncoderSet<MfAacEncoder>,
    packets: AudioFragmentSegmenter,
    ends: [u64; 4],
    reconcile: Instant,
}
impl Sound {
    fn start(
        c: &AppConfig,
        mode: AudioCaptureMode,
        run: u32,
        pts: i64,
        mic_telemetry: Arc<ActiveMicTelemetry>,
    ) -> Result<Self> {
        let mixer = AudioMixer48k::for_capture_run(mode, c.audio.clone(), run, pts);
        let enc = FourTrackAacEncoderSet::new_windows(AacEncoderConfig {
            bitrate_bps: c.aac_bitrate_bps.try_into()?,
            ..Default::default()
        })?;
        Ok(Self {
            sources: [
                Source::new(AudioSourceKind::Game),
                Source::new(AudioSourceKind::Discord),
            ],
            mic: MicrophoneCapturer::start_with_telemetry(
                MicrophoneConfig {
                    enabled: c.audio.microphone_enabled,
                    muted: c.audio.mic_muted,
                    device_id: None,
                },
                Some(mic_telemetry),
            ),
            mixer,
            enc,
            packets: AudioFragmentSegmenter::new(),
            ends: [0; 4],
            reconcile: Instant::now(),
        })
    }
    fn push(&mut self, batch: [Vec<EncodedAacPacket>; 4]) -> Result<()> {
        for (end, list) in self.ends.iter_mut().zip(&batch) {
            if let Some(p) = list.last() {
                *end = p.pts_48k + p.duration_48k as u64;
            }
        }
        self.packets.push_encoded_batch(batch)?;
        Ok(())
    }
    fn tick(&mut self, s: &ActiveSession, now: i64) -> Result<()> {
        if self.mixer.capture_mode().supports_process_loopback() && Instant::now() >= self.reconcile
        {
            self.reconcile = Instant::now() + Duration::from_secs(1);
            let live = snapshot_live_processes();
            let game = ProcessKey {
                pid: s.runtime.pid,
                creation_time_100ns: s.runtime.process_creation_time_100ns,
            };
            let discord: Vec<_> = live
                .iter()
                .filter(|p| {
                    !self.mixer.mix_config().discord_muted
                        && crate::detect::exe_basename(&p.exe_key).eq_ignore_ascii_case("discord.exe")
                })
                .map(|p| p.key)
                .collect();
            let a = self.sources[0].sync(&live, &[game], &mut self.mixer);
            let b = self.sources[1].sync(&live, &discord, &mut self.mixer);
            self.mixer
                .apply_overlap_resolution(&resolve_cross_source_overlap(&a, &b, &live));
        }
        for src in &self.sources {
            src.pump(&mut self.mixer)?;
        }
        self.mixer
            .set_mic_available(self.mic.status().is_available());
        for ev in self.mic.drain_events() {
            self.mixer.push_microphone_event(ev)?;
        }
        let until = hns_to_audio_48khz(now)? as u64;
        if until.saturating_sub(self.mixer.next_pts_48k()) > 96000 {
            return Err(WindowInterrupted.into());
        }
        while self.mixer.next_pts_48k() < until {
            let block = self.mixer.mix_next_block();
            let batch = self.enc.encode_mixed_block(&block)?;
            self.push(batch)?;
        }
        Ok(())
    }
}

struct Run {
    wgc: WgcWindowCapturer,
    h264: Option<MfH264Encoder>,
    sound: Sound,
    last: Option<CapturedGpuFrame>,
    last_pts: Option<i64>,
    last_packet_ms: u64,
    thumbs: ThumbnailWorker,
    images: Vec<ThumbnailPayload>,
    pending: Option<SealedVideoSegment>,
    health_due: Instant,
    started: Instant,
}
pub(super) struct Recording {
    active: ActiveSession,
    cfg: AppConfig,
    run: Option<Run>,
    video: Option<VideoFragmentAssembler>,
    stored: Option<(i64, [u8; 32])>,
    last_published_segment: Option<(i64, u32, u64, u64)>,
    check_tail: Instant,
    segment_start: u64,
}
pub(super) struct Storage {
    pub index: StoreIndex,
    pub root: ManagedBufferRoot,
    pub fifo: RetentionEngine,
    pub clock: Arc<SystemClock>,
    pub control: Arc<dyn RuntimeControlBridge>,
}
impl Storage {
    // Serializado na mesma thread que publica o IDR e escolhe entre pin e snapshot.
    pub fn reconcile_tails(
        &mut self,
        waits: &mut std::collections::HashMap<i64, Instant>,
    ) -> Result<()> {
        let ids = self.index.awaiting_tails()?;
        waits.retain(|k, _| ids.contains(k));
        for key in ids {
            let elapsed = waits.entry(key).or_insert_with(Instant::now).elapsed();
            let Some(job) = self.index.get_export(key)? else {
                continue;
            };
            if job.state != ExportDbState::AwaitingTail {
                continue;
            }
            let now = self.clock.now_utc_ms();
            let pinned = self.index.get_export_pinned_segment_ids(key)?;
            if pinned
                .last()
                .and_then(|id| self.index.get_segment(*id).ok().flatten())
                .is_some_and(|s| s.end_ms >= job.out_ms)
            {
                self.index
                    .promote_awaiting_tail_to_queued(key, None, &[], now)?;
            } else if elapsed >= Duration::from_secs(8) {
                self.index.transition_export_state(
                    key,
                    ExportDbState::Failed,
                    now,
                    Some("tail_timeout"),
                )?;
            } else if elapsed >= Duration::from_secs(2) {
                self.control
                    .set_capture_diagnostic(Some("Finalizando trecho".into()));
            }
        }
        Ok(())
    }
    pub fn reserve(&mut self, c: &AppConfig, bytes: u64) -> Result<()> {
        let report = self
            .fifo
            .run_maintenance(&mut self.index, c, &self.root, bytes)?;
        self.control
            .set_free_volume_bytes(report.free_bytes_observed.unwrap_or_default());
        if report.storage_pressure || report.volume_offline {
            return Err("buffer sem espaço ou offline".into());
        }
        Ok(())
    }
}
impl Recording {
    pub fn new(s: ActiveSession, cfg: AppConfig) -> Self {
        Self {
            active: s,
            cfg,
            run: None,
            video: None,
            stored: None,
            last_published_segment: None,
            check_tail: Instant::now(),
            segment_start: 0,
        }
    }

    /// Aplica alterações não-estruturais (export_root, retenção, ganhos/mutes, regras de pausa)
    /// sem derrubar o pipeline de captura ativo nem reiniciar `session_id`/`run_no`.
    pub fn update_non_media_config(&mut self, cfg: AppConfig) {
        if let Some(r) = &mut self.run {
            r.sound.mic.set_muted(cfg.audio.mic_muted);
            r.sound.mixer.set_mix_config(cfg.audio.clone());
        }
        self.cfg = cfg;
    }

    pub fn start(
        &mut self,
        s: ActiveSession,
        db: &mut Storage,
        mode: AudioCaptureMode,
    ) -> Result<()> {
        db.reserve(&self.cfg, MAX_FRAGMENT_BYTES)?;
        if let Some(v) = &mut self.video {
            v.notify_resume_from_pause(s.last_break_reason)?;
        }
        let run = self.video.as_ref().map_or(1, |v| v.current_run_no());
        let now = s.clock.relative_100ns(db.clock.now_qpc())?;
        self.segment_start = (now / 10000) as u64;
        let c = &self.cfg;
        let sound = Sound::start(c, mode, run, now, db.control.active_mic_telemetry())?;
        let mut config = WgcCaptureConfig::for_window(s.runtime.hwnd);
        config.max_output_width = c.max_width;
        config.max_output_height = c.max_height;
        config.ultrawide_16_9_crop = c.ultrawide_16_9_crop;
        let wgc = WgcWindowCapturer::start(config).map_err(|err| {
            crate::logging::log(format!("Falha ao adquirir janela: {err}"));
            WindowInterrupted
        })?;
        if let Some((id, _)) = self.stored {
            db.index
                .update_session_state(id, SessionDbState::Recording, None, None)?;
        }
        self.active = s;
        self.run = Some(Run {
            wgc,
            sound,
            h264: None,
            last: None,
            last_pts: None,
            last_packet_ms: 0,
            thumbs: ThumbnailWorker::spawn(
                2,
                DEFAULT_THUMBNAIL_JPEG_QUALITY,
                Arc::new(WicThumbnailEncoder),
                None,
            )?,
            images: vec![],
            pending: None,
            health_due: Instant::now(),
            started: Instant::now(),
        });
        Ok(())
    }

    pub fn tick(&mut self, db: &mut Storage) -> Result<bool> {
        let r = self.run.as_mut().ok_or("captura inativa")?;
        let now = self.active.clock.relative_100ns(db.clock.now_qpc())?.max(0);
        if Instant::now() >= r.health_due {
            r.health_due = Instant::now() + Duration::from_secs(1);
            let health = Win32WindowHealthProbe.probe_window(self.active.runtime.hwnd);
            if !health.window_valid
                || health.is_hung
                || health.display_affinity.is_capture_blocked()
            {
                return Err(WindowInterrupted.into());
            }
        }
        r.sound.tick(&self.active, now)?;
        for event in r.wgc.thumbnails().try_iter() {
            if let ThumbnailGpuPollOutcome::Ready {
                meta,
                width,
                height,
                bgra_bytes,
                ..
            } = event
            {
                let ts = self
                    .active
                    .clock
                    .relative_100ns_from_absolute_hns((meta.timestamp_ms * 10000) as i64)?
                    .max(0);
                let _ = r.thumbs.try_submit(ThumbnailEncodeJob {
                    session_id: self.stored.map_or(0, |s| s.0),
                    segment_id: None,
                    seq: self.video.as_ref().map_or(1, |v| v.next_seq()),
                    generation: self.active.generation,
                    timestamp_ms: ts as u64 / 10000,
                    width,
                    height,
                    bgra_bytes,
                });
            }
        }
        for encoded_thumb in r.thumbs.poll_results() {
            let payload = encoded_thumb.to_payload();
            if let (Some((session_id, _)), Some((seg_id, seq, seg_start, seg_end))) =
                (self.stored, self.last_published_segment)
            {
                if payload.timestamp_ms >= seg_start && payload.timestamp_ms < seg_end {
                    if let Ok(params) =
                        write_thumbnail_atomic_unsynced(&db.root, session_id, seq, &payload)
                    {
                        let _ = db.index.attach_thumbnail_to_ready_segment(seg_id, &params);
                    }
                    continue;
                }
            }
            r.images.push(payload);
        }
        let mut newest = None;
        for ev in r.wgc.events().try_iter() {
            match ev {
                WgcCaptureEvent::Frame(f) => newest = Some(f),
                WgcCaptureEvent::WindowClosed => return Err(WindowInterrupted.into()),
                WgcCaptureEvent::PipelineError(e) => return Err(e.into()),
                WgcCaptureEvent::WindowUnavailable { diagnostic, .. } => {
                    crate::logging::log(diagnostic.to_string());
                    return Err(WindowInterrupted.into())
                }
            }
        }
        let step = 10_000_000 / self.cfg.fps as i64;
        let mut encoded = vec![];
        let pts = if let Some(f) = newest {
            let t = self
                .active
                .clock
                .relative_100ns_from_absolute_hns(f.meta.system_relative_time_100ns)?;
            r.last = Some(f);
            Some(t)
        } else if r.last.is_some() && r.last_pts.is_some_and(|last| now - last >= 10_000_000) {
            Some(now)
        } else {
            None
        };
        if let Some(t) =
            pts.filter(|&t| t >= 0 && r.last_pts.is_none_or(|prev| t - prev >= step - 5000))
        {
            let frame = r.last.as_ref().unwrap();
            let (w, h) = (frame.meta.output_width, frame.meta.output_height);
            if r.h264.is_none() {
                let c = H264EncoderConfig::from_app_config(&self.cfg, w, h);
                r.h264 = Some(MfH264Encoder::new(
                    r.wgc.d3d_device().clone(),
                    r.wgc.d3d_context().clone(),
                    c,
                )?);
                if self.video.is_none() {
                    let mut cfg = VideoAssemblerConfig::new(w, h, self.cfg.fps);
                    cfg.aac_audio_specific_config = r.sound.enc.audio_specific_config().to_vec();
                    cfg.aac_bitrate_bps = self.cfg.aac_bitrate_bps as u32;
                    self.video = Some(VideoFragmentAssembler::new(cfg));
                }
            }
            let enc = r.h264.as_mut().unwrap();
            if (enc.info().width, enc.info().height) != (w, h) {
                return Err("mudança de resolução".into());
            }
            let force = self
                .video
                .as_ref()
                .unwrap()
                .should_request_idr(hns_to_video_90khz(t)? as u64);
            encoded = enc.encode_nv12_texture(&frame.nv12_texture, t, step, force)?;
            r.last_pts = Some(t);
        }
        if r.started.elapsed() > Duration::from_secs(8)
            && (self.stored.is_none() || now as u64 / 10000 > self.segment_start + 8000)
        {
            return Err(WindowInterrupted.into());
        }
        self.accept(db, encoded)?;
        self.publish(db, false)?;
        if Instant::now() >= self.check_tail {
            self.check_tail = Instant::now() + Duration::from_millis(100);
            self.tails(db, false)?;
        }
        Ok(self.video.as_ref().is_some_and(|v| !v.is_awaiting_idr()) && self.stored.is_some())
    }

    fn accept(&mut self, db: &mut Storage, packets: Vec<EncodedH264Packet>) -> Result<()> {
        for p in packets {
            let v = self.video.as_mut().unwrap();
            let pts = hns_to_video_90khz(p.pts_100ns)? as u64;
            let ms = pts_90k_to_ms(pts);
            let utc = self.active.clock.utc_ms_for_relative_ms(ms as i64);
            let sealed = v.push_annex_b_packet(&p.annex_b, pts, utc)?;
            if let Some(init) = v.init_config() {
                let hash = init.compute_config_hash_bytes();
                if let Some((_, old)) = self.stored {
                    if old != hash {
                        return Err("SPS/PPS alterado".into());
                    }
                } else {
                    let s = &self.active;
                    let game = db
                        .index
                        .upsert_game(&s.identity.exe_key, &s.identity.display_name)?;
                    let row = db.index.create_session(&NewSessionParams {
                        game_id: game.game_id,
                        root_path: db.root.dir_string(),
                        init_path: format!("pending-{}", crate::generate_request_key_hex()?),
                        init_bytes: 0,
                        started_utc_ms: s.clock.started_utc_ms,
                        qpc_origin: s.clock.qpc_origin,
                        qpc_frequency: s.clock.qpc_frequency,
                        width: init.width,
                        height: init.height,
                        config_hash: init.compute_config_hash_hex(),
                    })?;
                    self.stored = Some((row.session_id, hash));
                    db.control
                        .recording_event(super::CoreEvent::SessionStateChanged {
                            session_id: row.session_id,
                            state: "recording".into(),
                            run_no: self.active.run_no,
                        });
                    SegmentWriter::new().write_session_init(
                        &mut db.index,
                        row.session_id,
                        &db.root,
                        &init,
                    )?;
                }
            }
            let r = self.run.as_mut().unwrap();
            r.last_packet_ms = ms;
            if let Some(seg) = sealed {
                if r.pending.is_some() {
                    return Err("fila de áudio saturada".into());
                }
                self.segment_start = ms;
                r.pending = Some(seg);
            }
        }
        Ok(())
    }

    fn publish(&mut self, db: &mut Storage, last: bool) -> Result<()> {
        let r = self.run.as_mut().unwrap();
        let Some(seg) = &r.pending else { return Ok(()) };
        if !last && r.sound.ends.iter().any(|&e| e < seg.end_ms * 48) {
            return Ok(());
        }
        let (id, hash) = self.stored.ok_or("SPS/PPS ausentes")?;
        let jobs = db.index.list_awaiting_tail_exports_for_session(id)?;
        let pins = jobs
            .iter()
            .filter(|j| j.out_ms > seg.start_ms && j.in_ms < seg.end_ms)
            .map(|j| j.export_id)
            .collect();
        let (mut images, future) = std::mem::take(&mut r.images)
            .into_iter()
            .partition::<Vec<_>, _>(|i| i.timestamp_ms < seg.end_ms);
        r.images = future;
        images.retain(|i| i.timestamp_ms >= seg.start_ms);
        db.reserve(&self.cfg, MAX_FRAGMENT_BYTES)?;
        let mask = r.sound.mixer.current_source_mask();
        let seg_start = seg.start_ms;
        let seg_end = seg.end_ms;
        let seg_run = seg.run_no;
        let seg_seq = seg.seq;
        let published = publish_sealed_five_track_segment(
            &SegmentWriter::new(),
            &mut db.index,
            &db.root,
            id,
            seg,
            &mut r.sound.packets,
            last,
            mask,
            hash,
            images,
            pins,
        )?;
        db.control
            .recording_event(super::CoreEvent::SegmentPublished {
                session_id: id,
                segment_id: published.segment_id,
                seq: seg_seq,
                run_no: seg_run,
                start_ms: seg_start,
                end_ms: seg_end,
                thumbnails_written: published.thumbnails_written,
            });
        self.last_published_segment = Some((published.segment_id, seg_seq, seg_start, seg_end));
        crate::logging::log(format!(
            "Segmento selado: id={} session={} run={} seq={} dur={}ms thumbs={}",
            published.segment_id,
            id,
            seg_run,
            seg_seq,
            seg_end.saturating_sub(seg_start),
            published.thumbnails_written
        ));
        r.pending = None;
        Ok(())
    }

    pub fn has_open_media(&self) -> bool {
        self.stored.is_some() && self.run.is_some()
    }

    pub fn save(&mut self, db: &mut Storage, e: ActorEffect) -> Result<()> {
        let ActorEffect::ReserveSaveLast {
            in_ms,
            out_ms,
            game_name,
            request_key,
            ..
        } = e
        else {
            return Ok(());
        };
        let (id, _) = self.stored.ok_or("aguardando primeiro IDR")?;
        let ready = db.index.list_ready_segments_for_session(id)?;
        let out_ms = if self.run.is_none() {
            ready.last().ok_or("nenhum trecho pronto")?.end_ms
        } else {
            out_ms
        };
        let ready_segment_ids = select_ready_segment_ids_for_save_last(&ready, in_ms, out_ms);
        let timestamp = crate::media::format_local_timestamp_for_filename();
        let local_path = crate::media::build_unique_export_path(
            &self.cfg.export_root,
            &game_name,
            ExportMode::Mixed,
            &timestamp,
        )
        .to_string_lossy()
        .into_owned();
        db.index.create_save_last_export(&CreateSaveLastParams {
            request_key,
            session_id: id,
            game_name,
            in_ms,
            out_ms,
            mode: ExportMode::Mixed,
            local_path,
            created_utc_ms: db.clock.now_utc_ms(),
            ready_segment_ids,
            tail_snapshot_path: None,
        })?;
        self.tails(db, self.run.is_none())
    }
    fn tails(&mut self, db: &mut Storage, closing: bool) -> Result<()> {
        let Some((id, _)) = self.stored else {
            return Ok(());
        };
        let now = db.clock.now_utc_ms();
        for job in db.index.list_awaiting_tail_exports_for_session(id)? {
            let key = job.export_id;
            let pins = db.index.get_export_pinned_segment_ids(key)?;
            if pins
                .last()
                .and_then(|&p| db.index.get_segment(p).ok().flatten())
                .is_some_and(|seg| seg.end_ms >= job.out_ms)
            {
                db.index
                    .promote_awaiting_tail_to_queued(key, None, &[], now)?;
            } else if closing {
                db.index.transition_export_state(
                    key,
                    ExportDbState::Failed,
                    now,
                    Some("tail_incomplete"),
                )?;
            } else if let Some(r) = &self.run {
                if r.pending.is_none()
                    && r.last_packet_ms >= job.out_ms
                    && r.sound.ends.iter().all(|&e| e >= job.out_ms * 48)
                {
                    finalize_save_last_with_open_tail(
                        &SegmentWriter::new(),
                        &mut db.index,
                        &db.root,
                        key,
                        self.video.as_ref().unwrap(),
                        &r.sound.packets,
                        Some(job.out_ms * 90),
                        r.sound.mixer.current_source_mask(),
                        now,
                    )?;
                }
            }
        }
        Ok(())
    }
    pub fn pause(&mut self, db: &mut Storage) -> Result<()> {
        if let Some(r) = &mut self.run {
            r.wgc.stop();
            let batch = r.sound.enc.drain_all()?;
            r.sound.push(batch)?;
            let packets = match &mut r.h264 {
                Some(enc) => enc.drain()?,
                None => vec![],
            };
            self.accept(db, packets)?;
            self.publish(db, false)?;
            if let Some(v) = &mut self.video {
                let r = self.run.as_mut().unwrap();
                if r.pending.is_some() {
                    return Err("AAC incompleto".into());
                }
                r.pending = v.flush_open_segment()?;
                self.publish(db, true)?;
            }
            self.run = None;
            self.tails(db, true)?;
            if let Some((id, _)) = self.stored {
                db.index
                    .update_session_state(id, SessionDbState::Paused, None, None)?;
            }
        }
        Ok(())
    }
    pub fn close(mut self, db: &mut Storage) -> Result<()> {
        let result = self.pause(db);
        if let Some((id, _)) = self.stored {
            db.index.update_session_state(
                id,
                if result.is_ok() {
                    SessionDbState::Closed
                } else {
                    SessionDbState::Interrupted
                },
                Some(db.clock.now_utc_ms()),
                Some(if result.is_ok() {
                    "normal"
                } else {
                    "media_fault"
                }),
            )?;
            self.tails(db, true)?;
            for target in db.index.cleanup_empty_closed_sessions()? {
                if let Ok(path) = db.root.resolve_safe_rel_path(&target.init_path) {
                    let _ = remove_file_with_retry(&path);
                }
            }
        }
        result
    }
}
