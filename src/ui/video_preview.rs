use crate::logging::log;
use crate::media::{
    DecodedPreviewFrame, PreviewPlaybackClock, SessionMediaLayout, SessionVideoReader,
    DEFAULT_PREVIEW_MAX_HEIGHT, DEFAULT_PREVIEW_MAX_WIDTH,
};
use crate::ui::preview::{find_nearest_thumbnail, PreviewTextureManager};
use crate::ipc::protocol::ThumbnailDescriptor;
use crossbeam_channel::{bounded, Receiver, Sender, TryRecvError};
use eframe::egui;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WorkerPlayConfig {
    play_gen: u64,
    start_ms: u64,
    stop_ms: u64,
    started_at: Instant,
}

struct WorkerSharedState {
    shutdown: bool,
    layout: Option<SessionMediaLayout>,
    layout_gen: u64,
    pending_seek: Option<(u64, u64)>,
    playing: Option<WorkerPlayConfig>,
}

enum WorkerOutput {
    Frame {
        frame: DecodedPreviewFrame,
        seek_gen: u64,
    },
    Error {
        session_id: i64,
        message: String,
    },
}

struct PreviewWorkerHandle {
    shared: Arc<(Mutex<WorkerSharedState>, Condvar)>,
    out_rx: Receiver<WorkerOutput>,
    join: Option<JoinHandle<()>>,
}

impl PreviewWorkerHandle {
    fn spawn() -> Self {
        let shared = Arc::new((
            Mutex::new(WorkerSharedState {
                shutdown: false,
                layout: None,
                layout_gen: 0,
                pending_seek: None,
                playing: None,
            }),
            Condvar::new(),
        ));
        let (out_tx, out_rx) = bounded::<WorkerOutput>(4);
        let worker_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("izanagi-video-preview".to_string())
            .spawn(move || preview_worker_loop(worker_shared, out_tx))
            .ok();

        Self {
            shared,
            out_rx,
            join,
        }
    }
}

impl Drop for PreviewWorkerHandle {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            guard.playing = None;
            guard.pending_seek = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

fn send_latest_output(tx: &Sender<WorkerOutput>, msg: WorkerOutput) {
    let _ = tx.try_send(msg);
}

fn preview_worker_loop(
    shared: Arc<(Mutex<WorkerSharedState>, Condvar)>,
    out_tx: Sender<WorkerOutput>,
) {
    let (lock, cvar) = &*shared;
    let mut reader: Option<SessionVideoReader> = None;
    let mut active_layout_gen: u64 = 0;
    let mut active_play_gen: u64 = 0;
    let mut failed_layout_gen: Option<u64> = None;

    loop {
        let (layout_update, seek_req, play_req) = {
            let Ok(mut guard) = lock.lock() else {
                break;
            };
            loop {
                if guard.shutdown {
                    return;
                }
                let has_layout_change = guard.layout_gen != active_layout_gen;
                let has_seek = guard.pending_seek.is_some();
                let has_play = guard.playing.is_some()
                    && failed_layout_gen != Some(guard.layout_gen);
                if has_layout_change || has_seek || has_play {
                    break;
                }
                match cvar.wait(guard) {
                    Ok(g) => guard = g,
                    Err(_) => return,
                }
            }

            let layout_update = if guard.layout_gen != active_layout_gen {
                active_layout_gen = guard.layout_gen;
                failed_layout_gen = None;
                Some(guard.layout.clone())
            } else {
                None
            };
            let seek_req = guard.pending_seek.take();
            let play_req = guard.playing;
            (layout_update, seek_req, play_req)
        };

        if let Some(maybe_layout) = layout_update {
            match maybe_layout {
                None => {
                    reader = None;
                }
                Some(layout) => {
                    let same_session = reader
                        .as_ref()
                        .is_some_and(|r| r.session_id() == layout.session_id);
                    if same_session {
                        if let Some(r) = reader.as_mut() {
                            r.update_layout(layout);
                        }
                    } else {
                        let sid = layout.session_id;
                        match SessionVideoReader::open(
                            layout,
                            DEFAULT_PREVIEW_MAX_WIDTH,
                            DEFAULT_PREVIEW_MAX_HEIGHT,
                        ) {
                            Ok(r) => {
                                reader = Some(r);
                            }
                            Err(err) => {
                                reader = None;
                                failed_layout_gen = Some(active_layout_gen);
                                let msg = err.to_string();
                                log(format!(
                                    "Preview H.264: falha ao abrir sessão {sid} ({msg}); mantendo fallback de miniatura."
                                ));
                                send_latest_output(
                                    &out_tx,
                                    WorkerOutput::Error {
                                        session_id: sid,
                                        message: msg,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }

        // 1) Prioridade absoluta para o pedido de scrub mais recente (coalescido).
        if let Some((seek_gen, target_ms)) = seek_req {
            if let Some(r) = reader.as_mut() {
                let sid = r.session_id();
                match r.decode_frame_at(target_ms) {
                    Ok(Some(frame)) => {
                        send_latest_output(&out_tx, WorkerOutput::Frame { frame, seek_gen });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let msg = err.to_string();
                        log(format!(
                            "Preview H.264: erro no scrub {target_ms} ms da sessão {sid}: {msg}"
                        ));
                        send_latest_output(
                            &out_tx,
                            WorkerOutput::Error {
                                session_id: sid,
                                message: msg,
                            },
                        );
                    }
                }
            }
            continue;
        }

        // 2) Reprodução contínua (Play/Pause) respeitando cadência real de PTS.
        if let Some(play_cfg) = play_req {
            let Some(r) = reader.as_mut() else {
                // Sem leitor H.264 ativo: dorme brevemente para não girar CPU.
                if let Ok(guard) = lock.lock() {
                    let _ = cvar.wait_timeout(guard, Duration::from_millis(40));
                }
                continue;
            };
            let sid = r.session_id();

            let next_frame_res = if active_play_gen != play_cfg.play_gen {
                active_play_gen = play_cfg.play_gen;
                r.decode_frame_at(play_cfg.start_ms)
            } else {
                r.decode_next_frame(play_cfg.stop_ms)
            };

            match next_frame_res {
                Ok(Some(frame)) => {
                    let frame_pts = frame.pts_ms;
                    // Espera até o instante real do PTS do quadro (acordando imediatamente em Pause/Seek).
                    let elapsed_ms = play_cfg.started_at.elapsed().as_millis() as u64;
                    let target_clock_ms = play_cfg.start_ms.saturating_add(elapsed_ms);
                    if frame_pts > target_clock_ms + 6 {
                        let wait_ms = (frame_pts - target_clock_ms).min(60);
                        if let Ok(guard) = lock.lock() {
                            if !guard.shutdown
                                && guard.pending_seek.is_none()
                                && guard
                                    .playing
                                    .is_some_and(|p| p.play_gen == play_cfg.play_gen)
                            {
                                let _ = cvar.wait_timeout(guard, Duration::from_millis(wait_ms));
                            }
                        }
                    }

                    // Descarta quadro se o usuário pausou ou fez scrub durante a espera.
                    let still_playing = lock
                        .lock()
                        .ok()
                        .is_some_and(|g| {
                            !g.shutdown
                                && g.pending_seek.is_none()
                                && g.playing.is_some_and(|p| p.play_gen == play_cfg.play_gen)
                        });
                    if still_playing {
                        send_latest_output(
                            &out_tx,
                            WorkerOutput::Frame {
                                frame,
                                seek_gen: 0,
                            },
                        );
                    }
                }
                Ok(None) => {
                    // Chegou ao fim do trecho/sessão: encerra reprodução no worker.
                    if let Ok(mut guard) = lock.lock() {
                        if guard
                            .playing
                            .is_some_and(|p| p.play_gen == play_cfg.play_gen)
                        {
                            guard.playing = None;
                        }
                    }
                }
                Err(err) => {
                    let msg = err.to_string();
                    log(format!(
                        "Preview H.264: erro durante Play na sessão {sid}: {msg}"
                    ));
                    failed_layout_gen = Some(active_layout_gen);
                    if let Ok(mut guard) = lock.lock() {
                        guard.playing = None;
                    }
                    send_latest_output(
                        &out_tx,
                        WorkerOutput::Error {
                            session_id: sid,
                            message: msg,
                        },
                    );
                }
            }
        }
    }
}

/// Ações interativas emitidas pelo player de vídeo 16:9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoViewportAction {
    TogglePlayPause,
}

/// Controlador assíncrono do player de vídeo na aba `Timeline & Clipes`.
/// Mantém uma única textura GPU reutilizável e decodificação H.264 fora da thread da UI.
pub struct AsyncVideoPreviewPlayer {
    pub clock: PreviewPlaybackClock,
    worker: Option<PreviewWorkerHandle>,
    texture: Option<egui::TextureHandle>,
    texture_session_id: Option<i64>,
    texture_pts_ms: Option<u64>,
    texture_size: [usize; 2],
    loaded_session_id: Option<i64>,
    loaded_segment_count: usize,
    layout_gen: u64,
    seek_gen: u64,
    play_gen: u64,
    last_requested_seek: Option<(i64, u64)>,
    pub decoding_pending: bool,
    pub decoder_error: Option<String>,
}

impl Default for AsyncVideoPreviewPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncVideoPreviewPlayer {
    pub fn new() -> Self {
        Self {
            clock: PreviewPlaybackClock::new(0, 0),
            worker: None,
            texture: None,
            texture_session_id: None,
            texture_pts_ms: None,
            texture_size: [0, 0],
            loaded_session_id: None,
            loaded_segment_count: 0,
            layout_gen: 0,
            seek_gen: 0,
            play_gen: 0,
            last_requested_seek: None,
            decoding_pending: false,
            decoder_error: None,
        }
    }

    fn ensure_worker(&mut self) -> &PreviewWorkerHandle {
        if self.worker.is_none() {
            self.worker = Some(PreviewWorkerHandle::spawn());
        }
        self.worker.as_ref().expect("worker inicializado")
    }

    pub fn loaded_session_id(&self) -> Option<i64> {
        self.loaded_session_id
    }

    pub fn loaded_segment_count(&self) -> usize {
        self.loaded_segment_count
    }

    pub fn is_playing(&self) -> bool {
        self.clock.is_playing()
    }

    pub fn has_decoded_frame_for(&self, session_id: i64) -> bool {
        self.texture.is_some() && self.texture_session_id == Some(session_id)
    }

    pub fn clear(&mut self) {
        self.pause();
        self.texture = None;
        self.texture_session_id = None;
        self.texture_pts_ms = None;
        self.texture_size = [0, 0];
        self.loaded_session_id = None;
        self.loaded_segment_count = 0;
        self.last_requested_seek = None;
        self.decoding_pending = false;
        self.decoder_error = None;
        if let Some(worker) = &self.worker {
            let (lock, cvar) = &*worker.shared;
            if let Ok(mut guard) = lock.lock() {
                self.layout_gen = self.layout_gen.saturating_add(1);
                guard.layout = None;
                guard.layout_gen = self.layout_gen;
                guard.pending_seek = None;
                guard.playing = None;
                cvar.notify_all();
            }
        }
    }

    /// Atualiza o layout de mídia da sessão selecionada e dispara um scrub inicial se necessário.
    pub fn set_session_layout(&mut self, layout: SessionMediaLayout, initial_seek_ms: u64) {
        let session_changed = self.loaded_session_id != Some(layout.session_id);
        let seg_count = layout.segments.len();
        let sid = layout.session_id;

        if !session_changed && seg_count == self.loaded_segment_count {
            return;
        }

        if session_changed {
            self.pause();
            self.texture_session_id = None;
            self.texture_pts_ms = None;
            self.decoder_error = None;
            self.last_requested_seek = None;
        }

        if let (Some(first), Some(last)) = (layout.segments.first(), layout.segments.last()) {
            self.clock.set_bounds(first.start_ms, last.end_ms);
        }

        self.loaded_session_id = Some(sid);
        self.loaded_segment_count = seg_count;
        self.layout_gen = self.layout_gen.saturating_add(1);
        let new_layout_gen = self.layout_gen;

        let worker = self.ensure_worker();
        let (lock, cvar) = &*worker.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.layout = Some(layout);
            guard.layout_gen = new_layout_gen;
            cvar.notify_all();
        }

        if session_changed || self.texture_session_id != Some(sid) {
            self.request_seek(sid, initial_seek_ms);
        }
    }

    /// Solicita decodificação sob demanda do quadro mais próximo de `target_ms` (coalescendo scrubs rápidos).
    pub fn request_seek(&mut self, session_id: i64, target_ms: u64) {
        if self.loaded_session_id != Some(session_id) {
            return;
        }
        if self.last_requested_seek == Some((session_id, target_ms)) && !self.is_playing() {
            return;
        }
        self.clock.seek(target_ms, Instant::now());
        self.last_requested_seek = Some((session_id, target_ms));
        self.seek_gen = self.seek_gen.saturating_add(1);
        let gen = self.seek_gen;
        self.decoding_pending = true;

        let shared = Arc::clone(&self.ensure_worker().shared);
        let (lock, cvar) = &*shared;
        if let Ok(mut guard) = lock.lock() {
            guard.pending_seek = Some((gen, target_ms));
            if let Some(play_cfg) = guard.playing.as_mut() {
                self.play_gen = self.play_gen.saturating_add(1);
                play_cfg.play_gen = self.play_gen;
                play_cfg.start_ms = target_ms;
                play_cfg.started_at = Instant::now();
            }
            cvar.notify_all();
        };
    }

    /// Inicia reprodução contínua a partir de `start_ms` até `stop_ms` (respeitando corte ou sessão inteira).
    pub fn start_play(&mut self, start_ms: u64, min_ms: u64, stop_ms: u64) {
        let now = Instant::now();
        self.clock.set_bounds(min_ms, stop_ms);
        let actual_start = if start_ms >= stop_ms.saturating_sub(40) {
            min_ms
        } else {
            start_ms.clamp(min_ms, stop_ms)
        };
        self.clock.seek(actual_start, now);
        self.clock.play(now);
        if !self.clock.is_playing() {
            return;
        }
        self.play_gen = self.play_gen.saturating_add(1);
        let cfg = WorkerPlayConfig {
            play_gen: self.play_gen,
            start_ms: actual_start,
            stop_ms,
            started_at: now,
        };
        self.decoding_pending = true;

        let worker = self.ensure_worker();
        let (lock, cvar) = &*worker.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.pending_seek = None;
            guard.playing = Some(cfg);
            cvar.notify_all();
        }
    }

    pub fn pause(&mut self) {
        self.clock.pause(Instant::now());
        if let Some(worker) = &self.worker {
            let (lock, cvar) = &*worker.shared;
            if let Ok(mut guard) = lock.lock() {
                guard.playing = None;
                cvar.notify_all();
            }
        }
    }

    /// Atualiza o relógio de reprodução e drena os frames já decodificados para a textura `egui`.
    /// Retorna `(playhead_atualizado_option, houve_upload_de_frame)`.
    pub fn tick_and_upload(
        &mut self,
        ctx: &egui::Context,
        suspended: bool,
    ) -> (Option<u64>, bool) {
        if suspended {
            if self.is_playing() {
                self.pause();
            }
            return (None, false);
        }

        let updated_playhead = if self.clock.is_playing() {
            let (ms, reached_end) = self.clock.advance(Instant::now());
            if reached_end {
                self.pause();
            }
            Some(ms)
        } else {
            None
        };

        let mut latest_frame: Option<DecodedPreviewFrame> = None;
        if let Some(worker) = &self.worker {
            loop {
                match worker.out_rx.try_recv() {
                    Ok(WorkerOutput::Frame { frame, seek_gen }) => {
                        if seek_gen == 0 || seek_gen == self.seek_gen {
                            self.decoding_pending = false;
                        }
                        if Some(frame.session_id) == self.loaded_session_id {
                            self.decoder_error = None;
                            latest_frame = Some(frame);
                        }
                    }
                    Ok(WorkerOutput::Error {
                        session_id,
                        message,
                    }) => {
                        if Some(session_id) == self.loaded_session_id {
                            self.decoding_pending = false;
                            self.decoder_error = Some(message);
                        }
                    }
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }

        let mut uploaded = false;
        if let Some(frame) = latest_frame {
            let size = [frame.width as usize, frame.height as usize];
            if size[0] > 0 && size[1] > 0 && frame.rgba.len() == size[0] * size[1] * 4 {
                let image = egui::ColorImage::from_rgba_unmultiplied(size, &frame.rgba);
                match self.texture.as_mut() {
                    Some(tex) => {
                        tex.set(image, egui::TextureOptions::LINEAR);
                    }
                    None => {
                        let tex = ctx.load_texture(
                            "izanagi_video_preview_main",
                            image,
                            egui::TextureOptions::LINEAR,
                        );
                        self.texture = Some(tex);
                    }
                }
                self.texture_session_id = Some(frame.session_id);
                self.texture_pts_ms = Some(frame.pts_ms);
                self.texture_size = size;
                uploaded = true;
            }
        }

        (updated_playhead, uploaded)
    }

    /// Renderiza o viewport central 16:9 adaptativo do player de vídeo com fallback imediato
    /// para a miniatura 160×90 mais próxima (nunca pisca preto durante scrub ou erro MFT).
    #[allow(clippy::too_many_arguments)]
    pub fn render_viewport(
        &self,
        ui: &mut egui::Ui,
        selected_session_id: Option<i64>,
        game_name: Option<&str>,
        playhead_ms: u64,
        thumbnails: &[ThumbnailDescriptor],
        preview_mgr: &mut PreviewTextureManager,
        max_height_px: f32,
    ) -> Option<VideoViewportAction> {
        let mut action = None;
        let avail_w = ui.available_width().max(320.0_f32);
        let target_h = max_height_px.clamp(180.0_f32, 460.0_f32);
        let ideal_w = (target_h * (16.0_f32 / 9.0_f32)).min(avail_w);
        let ideal_h = (ideal_w * (9.0_f32 / 16.0_f32)).min(target_h);

        let (outer_rect, _) = ui.allocate_exact_size(
            egui::vec2(avail_w, ideal_h),
            egui::Sense::hover(),
        );
        let player_rect = egui::Rect::from_center_size(
            outer_rect.center(),
            egui::vec2(ideal_w, ideal_h),
        );

        let response = ui.interact(
            player_rect,
            ui.id().with("video_preview_viewport"),
            egui::Sense::click(),
        );
        if response.hovered() && selected_session_id.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if response.clicked() && selected_session_id.is_some() {
            action = Some(VideoViewportAction::TogglePlayPause);
        }

        let painter = ui.painter_at(player_rect);
        painter.rect_filled(
            player_rect,
            6.0_f32,
            egui::Color32::from_rgb(12, 15, 22),
        );
        painter.rect_stroke(
            player_rect,
            6.0_f32,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(44, 52, 68)),
            egui::StrokeKind::Inside,
        );

        let Some(sid) = selected_session_id else {
            painter.text(
                player_rect.center(),
                egui::Align2::CENTER_CENTER,
                "Selecione uma sessão gravada",
                egui::FontId::proportional(16.0_f32),
                egui::Color32::from_gray(160),
            );
            return action;
        };

        // Decide se usa o quadro H.264 decodificado ou o fallback imediato de miniatura 160×90.
        let use_decoded_video = self.texture.is_some()
            && self.texture_session_id == Some(sid)
            && (self.is_playing()
                || self
                    .texture_pts_ms
                    .is_some_and(|pts| pts.abs_diff(playhead_ms) <= 2_500)
                || find_nearest_thumbnail(thumbnails, playhead_ms).is_none());

        let mut drew_image = false;
        let mut showing_thumb_fallback = false;

        if use_decoded_video {
            if let Some(tex) = &self.texture {
                let tex_aspect = if self.texture_size[1] > 0 {
                    self.texture_size[0] as f32 / self.texture_size[1] as f32
                } else {
                    16.0_f32 / 9.0_f32
                };
                let img_rect = fit_rect_with_aspect(player_rect.shrink(1.0_f32), tex_aspect);
                painter.image(
                    tex.id(),
                    img_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0_f32, 0.0_f32), egui::pos2(1.0_f32, 1.0_f32)),
                    egui::Color32::WHITE,
                );
                drew_image = true;
            }
        }

        if !drew_image {
            if let Some(nearest) = find_nearest_thumbnail(thumbnails, playhead_ms) {
                if let Some(tex) = preview_mgr.get_texture(nearest.descriptor.thumbnail_id) {
                    let img_rect = fit_rect_with_aspect(player_rect.shrink(1.0_f32), 16.0_f32 / 9.0_f32);
                    painter.image(
                        tex.texture.id(),
                        img_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0_f32, 0.0_f32), egui::pos2(1.0_f32, 1.0_f32)),
                        egui::Color32::WHITE,
                    );
                    drew_image = true;
                    showing_thumb_fallback = true;
                }
            }
        }

        if !drew_image {
            let label = if self.decoding_pending {
                "Carregando preview..."
            } else {
                "Sem quadros disponíveis para esta sessão"
            };
            painter.text(
                player_rect.center(),
                egui::Align2::CENTER_CENTER,
                label,
                egui::FontId::proportional(14.0_f32),
                egui::Color32::from_gray(170),
            );
        }

        // Badge discreta no canto superior esquerdo (nome do jogo) e superior direito (status de fallback).
        if let Some(name) = game_name {
            let badge_pos = egui::pos2(player_rect.left() + 10.0_f32, player_rect.top() + 8.0_f32);
            let galley = painter.layout_no_wrap(
                name.to_string(),
                egui::FontId::proportional(12.0_f32),
                egui::Color32::from_gray(235),
            );
            let bg = egui::Rect::from_min_size(
                egui::pos2(badge_pos.x - 6.0_f32, badge_pos.y - 2.0_f32),
                galley.size() + egui::vec2(12.0_f32, 4.0_f32),
            );
            painter.rect_filled(bg, 4.0_f32, egui::Color32::from_rgba_unmultiplied(10, 12, 18, 175));
            painter.galley(badge_pos, galley, egui::Color32::WHITE);
        }

        if showing_thumb_fallback || self.decoder_error.is_some() {
            let note = if self.decoder_error.is_some() {
                "Preview em miniatura"
            } else {
                "Decodificando..."
            };
            let galley = painter.layout_no_wrap(
                note.to_string(),
                egui::FontId::proportional(11.0_f32),
                egui::Color32::from_gray(215),
            );
            let pos = egui::pos2(
                player_rect.right() - galley.size().x - 14.0_f32,
                player_rect.top() + 8.0_f32,
            );
            let bg = egui::Rect::from_min_size(
                egui::pos2(pos.x - 6.0_f32, pos.y - 2.0_f32),
                galley.size() + egui::vec2(12.0_f32, 4.0_f32),
            );
            painter.rect_filled(bg, 4.0_f32, egui::Color32::from_rgba_unmultiplied(10, 12, 18, 175));
            painter.galley(pos, galley, egui::Color32::WHITE);
        }

        // Botão Play central translúcido ao passar o mouse quando pausado.
        if !self.is_playing() && response.hovered() && drew_image {
            let center = player_rect.center();
            painter.circle_filled(
                center,
                26.0_f32,
                egui::Color32::from_rgba_unmultiplied(15, 20, 30, 180),
            );
            painter.circle_stroke(
                center,
                26.0_f32,
                egui::Stroke::new(1.5_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 210)),
            );
            let tri = vec![
                egui::pos2(center.x - 7.0_f32, center.y - 11.0_f32),
                egui::pos2(center.x - 7.0_f32, center.y + 11.0_f32),
                egui::pos2(center.x + 12.0_f32, center.y),
            ];
            painter.add(egui::Shape::convex_polygon(
                tri,
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 235),
                egui::Stroke::NONE,
            ));
        }

        action
    }
}

fn fit_rect_with_aspect(container: egui::Rect, aspect: f32) -> egui::Rect {
    let cw = container.width().max(1.0_f32);
    let ch = container.height().max(1.0_f32);
    let safe_aspect = aspect.clamp(0.5_f32, 4.0_f32);
    let container_aspect = cw / ch;
    let (w, h) = if container_aspect > safe_aspect {
        (ch * safe_aspect, ch)
    } else {
        (cw, cw / safe_aspect)
    };
    egui::Rect::from_center_size(container.center(), egui::vec2(w, h))
}
