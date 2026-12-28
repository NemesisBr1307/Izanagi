use crate::ipc::protocol::ThumbnailDescriptor;
use crate::store::index::{TimelineCursor, TimelineSegmentEntry};
use crate::ui::export::format_ms_short;
use crate::ui::preview::{find_nearest_thumbnail, PreviewTextureManager};
use eframe::egui;
use std::collections::BTreeSet;

/// Zoom mínimo/máximo da linha do tempo em milissegundos por pixel.
pub const MIN_ZOOM_MS_PER_PX: f64 = 20.0;
pub const MAX_ZOOM_MS_PER_PX: f64 = 60_000.0;
pub const DEFAULT_ZOOM_MS_PER_PX: f64 = 150.0;
pub const DEFAULT_TIMELINE_PAGE_LIMIT: u32 = 128;

/// Análise determinística de pausas deliberadas (`Paused(A)` / múltiplos `run_no`) dentro de uma seleção.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauseCrossingAnalysis {
    pub run_count: usize,
    pub deliberate_pause_count: usize,
    pub non_deliberate_break_count: usize,
    pub compacted_pause_ms: u64,
    pub pause_intervals: Vec<(u64, u64)>,
    pub requires_split_fallback: bool,
}

/// Inspeciona os segmentos carregados de `session_id` sobrepostos a `[in_ms, out_ms)` para sinalizar
/// pausas compactadas (`Paused(A)` / `break_reason == "focus"`) ou quebras não deliberadas (`loss`/`device`).
pub fn analyze_selection_pauses(
    entries: &[TimelineSegmentEntry],
    session_id: i64,
    in_ms: u64,
    out_ms: u64,
) -> PauseCrossingAnalysis {
    if out_ms <= in_ms {
        return PauseCrossingAnalysis::default();
    }

    let mut overlapping: Vec<&TimelineSegmentEntry> = entries
        .iter()
        .filter(|e| {
            e.segment.session_id == session_id
                && e.segment.end_ms > in_ms
                && e.segment.start_ms < out_ms
        })
        .collect();
    overlapping.sort_by_key(|e| (e.segment.start_ms, e.segment.seq));

    let mut runs = BTreeSet::new();
    let mut analysis = PauseCrossingAnalysis::default();
    let mut prev: Option<&TimelineSegmentEntry> = None;

    for entry in overlapping {
        runs.insert(entry.segment.run_no);
        if let Some(p) = prev {
            if entry.segment.run_no != p.segment.run_no {
                let gap_start = p.segment.end_ms;
                let gap_end = entry.segment.start_ms.max(gap_start);
                let gap_ms = gap_end.saturating_sub(gap_start);
                if gap_ms > 0 {
                    analysis.pause_intervals.push((gap_start, gap_end));
                    analysis.compacted_pause_ms = analysis.compacted_pause_ms.saturating_add(gap_ms);
                }
                if entry.segment.break_reason == "focus" {
                    analysis.deliberate_pause_count += 1;
                } else {
                    analysis.non_deliberate_break_count += 1;
                    analysis.requires_split_fallback = true;
                }
            }
        }
        prev = Some(entry);
    }

    analysis.run_count = runs.len();
    analysis
}

/// Estado interativo da linha do tempo paginada por janela UTC (B9).
#[derive(Debug, Clone)]
pub struct TimelineState {
    pub window_start_utc_ms: i64,
    pub window_end_utc_ms: i64,
    pub zoom_ms_per_px: f64,
    pub view_offset_ms: f64,
    pub page_limit: u32,
    pub entries: Vec<TimelineSegmentEntry>,
    pub next_cursor: Option<TimelineCursor>,
    pub has_more: bool,
    pub selected_session_id: Option<i64>,
    pub scrub_ms: u64,
    pub hover_ms: Option<u64>,
    pub thumbnails: Vec<ThumbnailDescriptor>,
}

impl TimelineState {
    pub fn new(now_utc_ms: i64) -> Self {
        let two_hours_ms = 2 * 3_600 * 1_000;
        Self {
            window_start_utc_ms: now_utc_ms.saturating_sub(two_hours_ms),
            window_end_utc_ms: now_utc_ms.saturating_add(60_000),
            zoom_ms_per_px: DEFAULT_ZOOM_MS_PER_PX,
            view_offset_ms: 0.0,
            page_limit: DEFAULT_TIMELINE_PAGE_LIMIT,
            entries: Vec::new(),
            next_cursor: None,
            has_more: false,
            selected_session_id: None,
            scrub_ms: 0,
            hover_ms: None,
            thumbnails: Vec::new(),
        }
    }

    pub fn clear_entries(&mut self) {
        self.entries.clear();
        self.next_cursor = None;
        self.has_more = false;
    }

    /// Anexa uma página retornada por `QueryTimeline` mantendo ordenação e sem duplicar `segment_id`.
    pub fn append_page(
        &mut self,
        items: Vec<TimelineSegmentEntry>,
        next_cursor: Option<TimelineCursor>,
        has_more: bool,
    ) {
        let mut seen: BTreeSet<i64> = self.entries.iter().map(|e| e.segment.segment_id).collect();
        for item in items {
            if seen.insert(item.segment.segment_id) {
                self.entries.push(item);
            }
        }
        self.entries
            .sort_by_key(|e| (e.segment.start_utc_ms, e.segment.segment_id));
        self.next_cursor = next_cursor;
        self.has_more = has_more;

        if self.selected_session_id.is_none() {
            if let Some(last) = self.entries.last() {
                self.selected_session_id = Some(last.segment.session_id);
            }
        }
    }

    pub fn session_entries(&self, session_id: i64) -> Vec<&TimelineSegmentEntry> {
        let mut list: Vec<&TimelineSegmentEntry> = self
            .entries
            .iter()
            .filter(|e| e.segment.session_id == session_id)
            .collect();
        list.sort_by_key(|e| (e.segment.start_ms, e.segment.seq));
        list
    }

    pub fn session_bounds_ms(&self, session_id: i64) -> Option<(u64, u64)> {
        let mut min_start = u64::MAX;
        let mut max_end = 0u64;
        let mut found = false;
        for e in &self.entries {
            if e.segment.session_id == session_id {
                min_start = min_start.min(e.segment.start_ms);
                max_end = max_end.max(e.segment.end_ms);
                found = true;
            }
        }
        if found && max_end > min_start {
            Some((min_start, max_end))
        } else {
            None
        }
    }

    pub fn zoom_by(&mut self, factor: f64, anchor_ms: f64) {
        let old_zoom = self.zoom_ms_per_px;
        let new_zoom = (old_zoom * factor).clamp(MIN_ZOOM_MS_PER_PX, MAX_ZOOM_MS_PER_PX);
        let anchor_px = (anchor_ms - self.view_offset_ms) / old_zoom;
        self.zoom_ms_per_px = new_zoom;
        self.view_offset_ms = (anchor_ms - anchor_px * new_zoom).max(0.0);
    }

    pub fn pan_by_px(&mut self, delta_px: f32) {
        self.view_offset_ms = (self.view_offset_ms - f64::from(delta_px) * self.zoom_ms_per_px).max(0.0);
    }

    pub fn fit_selected_session(&mut self, viewport_width_px: f32) {
        let Some(sid) = self.selected_session_id else {
            return;
        };
        let Some((min_ms, max_ms)) = self.session_bounds_ms(sid) else {
            return;
        };
        let span = max_ms.saturating_sub(min_ms).max(1_000) as f64;
        let width = f64::from(viewport_width_px.max(200.0));
        self.zoom_ms_per_px = (span / width).clamp(MIN_ZOOM_MS_PER_PX, MAX_ZOOM_MS_PER_PX);
        self.view_offset_ms = min_ms as f64;
    }

    /// Calcula a janela relativa `[from_ms, to_ms)` atualmente visível na viewport de `viewport_width_px`.
    pub fn visible_range_ms(&self, viewport_width_px: f32) -> (u64, u64) {
        let start = self.view_offset_ms.max(0.0).floor() as u64;
        let span = (f64::from(viewport_width_px.max(100.0)) * self.zoom_ms_per_px).ceil() as u64;
        (start, start.saturating_add(span.max(1_000)))
    }

    pub fn distinct_sessions(&self) -> Vec<(i64, String, u32)> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for e in &self.entries {
            if seen.insert(e.segment.session_id) {
                out.push((
                    e.segment.session_id,
                    e.game_display_name.clone(),
                    e.game_color_rgb,
                ));
            }
        }
        out
    }
}

/// Eventos emitidos pelo painel interativo da linha do tempo.
#[derive(Debug, Clone)]
pub enum TimelineUiEvent {
    ReloadWindow,
    LoadNextPage,
    SelectSession {
        session_id: i64,
        game_name: String,
    },
    SelectionChanged {
        session_id: i64,
        game_name: String,
        in_ms: u64,
        out_ms: u64,
    },
}

/// Converte cor RGB 24-bit persistida em `games.color_rgb` para `egui::Color32`.
pub fn color32_from_rgb(rgb: u32) -> egui::Color32 {
    egui::Color32::from_rgb(
        ((rgb >> 16) & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        (rgb & 0xFF) as u8,
    )
}

/// Renderiza a linha do tempo interativa (zoom, pan, scrub, miniaturas 160×90, alças In/Out,
/// snap visual ao IDR, pausas hachuradas e Hover Frame Preview).
#[allow(clippy::too_many_arguments)]
pub fn render_timeline_panel(
    ui: &mut egui::Ui,
    timeline: &mut TimelineState,
    preview_mgr: &mut PreviewTextureManager,
    requested_in_ms: u64,
    requested_out_ms: u64,
    snapped_in_ms: Option<u64>,
    snapped_out_ms: Option<u64>,
) -> Vec<TimelineUiEvent> {
    let mut events = Vec::new();
    let avail_width = ui.available_width().max(320.0);

    // Barra superior de navegação e paginação UTC.
    ui.horizontal_wrapped(|ui| {
        ui.strong("Linha do Tempo");
        if ui.button("Recarregar janela").clicked() {
            events.push(TimelineUiEvent::ReloadWindow);
        }
        if timeline.has_more && ui.button("Carregar próxima página").clicked() {
            events.push(TimelineUiEvent::LoadNextPage);
        }
        ui.separator();
        if ui.button("Zoom +").clicked() {
            timeline.zoom_by(0.7, timeline.scrub_ms as f64);
        }
        if ui.button("Zoom -").clicked() {
            timeline.zoom_by(1.4, timeline.scrub_ms as f64);
        }
        if ui.button("Ajustar").clicked() {
            timeline.fit_selected_session(avail_width);
        }
        ui.separator();
        let cache_stats = preview_mgr.stats();
        ui.small(format!(
            "Segmentos: {} | Thumbs GPU LRU: {}/{}",
            timeline.entries.len(),
            cache_stats.len,
            cache_stats.capacity
        ));
    });

    // Seletor de sessões por jogo com cor determinística persistida em SQLite.
    let sessions = timeline.distinct_sessions();
    if !sessions.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.label("Sessões:");
            for (sid, name, rgb) in &sessions {
                let selected = timeline.selected_session_id == Some(*sid);
                let color = color32_from_rgb(*rgb);
                let btn = egui::Button::new(format!("#{sid} {name}"))
                    .fill(if selected {
                        color
                    } else {
                        egui::Color32::from_gray(48)
                    });
                if ui.add(btn).clicked() {
                    timeline.selected_session_id = Some(*sid);
                    timeline.fit_selected_session(avail_width);
                    events.push(TimelineUiEvent::SelectSession {
                        session_id: *sid,
                        game_name: name.clone(),
                    });
                }
            }
        });
    }

    let Some(active_sid) = timeline.selected_session_id else {
        ui.add_space(12.0);
        ui.label("Nenhum segmento `ready` na janela UTC atual.");
        return events;
    };

    let Some((min_ms, max_ms)) = timeline.session_bounds_ms(active_sid) else {
        ui.label("Sessão selecionada sem segmentos prontos.");
        return events;
    };
    let game_name = timeline
        .entries
        .iter()
        .find(|e| e.segment.session_id == active_sid)
        .map(|e| e.game_display_name.clone())
        .unwrap_or_else(|| format!("Sessão #{active_sid}"));

    // Canvas interativo da linha do tempo (faixa de segmentos + pausas + strip de miniaturas + alças In/Out).
    let canvas_height = 148.0;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(avail_width, canvas_height),
        egui::Sense::click_and_drag(),
    );

    // Zoom por roda do mouse sobre a timeline e pan com botão do meio/direito.
    if response.hovered() {
        let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll_y.abs() > 0.5 {
            let anchor = timeline.hover_ms.unwrap_or(timeline.scrub_ms) as f64;
            let factor = if scroll_y > 0.0 { 0.85 } else { 1.18 };
            timeline.zoom_by(factor, anchor);
        }
    }
    if response.dragged_by(egui::PointerButton::Secondary)
        || response.dragged_by(egui::PointerButton::Middle)
    {
        timeline.pan_by_px(response.drag_delta().x);
    }

    let view_offset_ms = timeline.view_offset_ms;
    let zoom_ms_per_px = timeline.zoom_ms_per_px;
    let ms_to_x = |ms: u64| -> f32 {
        rect.left() + (((ms as f64) - view_offset_ms) / zoom_ms_per_px) as f32
    };
    let x_to_ms = |x: f32| -> u64 {
        let rel_px = f64::from((x - rect.left()).max(0.0));
        let raw = (view_offset_ms + rel_px * zoom_ms_per_px).max(0.0) as u64;
        raw.clamp(min_ms, max_ms)
    };

    if let Some(pos) = response.hover_pos() {
        timeline.hover_ms = Some(x_to_ms(pos.x));
    } else {
        timeline.hover_ms = None;
    }

    // Clique / arrasto com botão esquerdo move scrub (Shift+clique ajusta Out, Ctrl+clique ajusta In).
    if response.clicked() || response.dragged_by(egui::PointerButton::Primary) {
        if let Some(pos) = response.interact_pointer_pos() {
            let target_ms = x_to_ms(pos.x);
            let mods = ui.input(|i| i.modifiers);
            if mods.shift {
                let new_out = target_ms.max(requested_in_ms.saturating_add(100));
                events.push(TimelineUiEvent::SelectionChanged {
                    session_id: active_sid,
                    game_name: game_name.clone(),
                    in_ms: requested_in_ms,
                    out_ms: new_out.min(max_ms),
                });
            } else if mods.ctrl {
                let new_in = target_ms.min(requested_out_ms.saturating_sub(100));
                events.push(TimelineUiEvent::SelectionChanged {
                    session_id: active_sid,
                    game_name: game_name.clone(),
                    in_ms: new_in.max(min_ms),
                    out_ms: requested_out_ms,
                });
            } else {
                timeline.scrub_ms = target_ms;
            }
        }
    }

    let session_entries = timeline.session_entries(active_sid);
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, egui::Color32::from_rgb(24, 26, 32));
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0_f32, egui::Color32::from_gray(70)),
        egui::StrokeKind::Inside,
    );

    let seg_band = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.top() + 8.0),
        egui::pos2(rect.right(), rect.top() + 34.0),
    );
    let thumb_band = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.top() + 40.0),
        egui::pos2(rect.right(), rect.top() + 130.0),
    );

    // 1) Desenha blocos de segmentos e hachura de pausas deliberadas (`Paused(A)` / múltiplos `run_no`).
    let mut prev_seg_end: Option<(u64, u32)> = None;
    for entry in &session_entries {
        let seg = &entry.segment;
        let x0 = ms_to_x(seg.start_ms).clamp(rect.left(), rect.right());
        let x1 = ms_to_x(seg.end_ms).clamp(rect.left(), rect.right());
        if x1 > x0 {
            let color = color32_from_rgb(entry.game_color_rgb);
            let seg_rect = egui::Rect::from_min_max(
                egui::pos2(x0, seg_band.top()),
                egui::pos2(x1, seg_band.bottom()),
            );
            painter.rect_filled(seg_rect, 2.0, color);
            painter.rect_stroke(
                seg_rect,
                2.0,
                egui::Stroke::new(1.0_f32, egui::Color32::from_black_alpha(120)),
                egui::StrokeKind::Inside,
            );
        }

        if let Some((prev_end, prev_run)) = prev_seg_end {
            if seg.run_no != prev_run && seg.start_ms > prev_end {
                let gx0 = ms_to_x(prev_end).clamp(rect.left(), rect.right());
                let gx1 = ms_to_x(seg.start_ms).clamp(rect.left(), rect.right());
                if gx1 > gx0 + 1.0 {
                    let gap_rect = egui::Rect::from_min_max(
                        egui::pos2(gx0, seg_band.top()),
                        egui::pos2(gx1, thumb_band.bottom()),
                    );
                    painter.rect_filled(
                        gap_rect,
                        0.0,
                        egui::Color32::from_rgba_unmultiplied(230, 175, 45, 48),
                    );
                    // Hachura diagonal visual para pausa deliberada.
                    let mut hx = gx0;
                    while hx < gx1 {
                        painter.line_segment(
                            [
                                egui::pos2(hx, gap_rect.bottom()),
                                egui::pos2((hx + 12.0).min(gx1), gap_rect.top()),
                            ],
                            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(235, 190, 60)),
                        );
                        hx += 10.0;
                    }
                }
            }
        }
        prev_seg_end = Some((seg.end_ms, seg.run_no));
    }

    // 2) Strip de miniaturas 160×90 na área visível (com placeholder em cache frio / `Gone`).
    let thumb_w = 112.0f32;
    let thumb_h = 63.0f32;
    let mut last_drawn_right = rect.left() - 4.0;
    for desc in &timeline.thumbnails {
        let tx = ms_to_x(desc.timestamp_ms);
        if tx + thumb_w < rect.left() || tx > rect.right() {
            continue;
        }
        if tx < last_drawn_right + 4.0 {
            continue;
        }
        let tile = egui::Rect::from_min_size(
            egui::pos2(tx, thumb_band.top() + 12.0),
            egui::vec2(thumb_w, thumb_h),
        );
        if let Some(cached) = preview_mgr.get_texture(desc.thumbnail_id) {
            painter.image(
                cached.texture.id(),
                tile,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        } else {
            let bg = if preview_mgr.is_gone(desc.thumbnail_id) {
                egui::Color32::from_rgb(65, 42, 42)
            } else {
                egui::Color32::from_rgb(42, 46, 56)
            };
            painter.rect_filled(tile, 2.0, bg);
            let txt = if preview_mgr.is_gone(desc.thumbnail_id) {
                "Expirada"
            } else {
                "160×90..."
            };
            painter.text(
                tile.center(),
                egui::Align2::CENTER_CENTER,
                txt,
                egui::FontId::proportional(11.0),
                egui::Color32::from_gray(190),
            );
        }
        painter.rect_stroke(
            tile,
            2.0,
            egui::Stroke::new(1.0_f32, egui::Color32::from_gray(85)),
            egui::StrokeKind::Inside,
        );
        last_drawn_right = tile.right();
    }

    // 3) Sobreposição visual do ajuste IDR efetivo (verde) e da seleção solicitada In/Out (azul).
    if let (Some(ain), Some(aout)) = (snapped_in_ms, snapped_out_ms) {
        if aout > ain {
            let sx0 = ms_to_x(ain).clamp(rect.left(), rect.right());
            let sx1 = ms_to_x(aout).clamp(rect.left(), rect.right());
            let idr_rect = egui::Rect::from_min_max(
                egui::pos2(sx0, rect.top()),
                egui::pos2(sx1, rect.bottom()),
            );
            painter.rect_filled(
                idr_rect,
                0.0,
                egui::Color32::from_rgba_unmultiplied(70, 210, 120, 32),
            );
            painter.line_segment(
                [egui::pos2(sx0, rect.top()), egui::pos2(sx0, rect.bottom())],
                egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(80, 225, 130)),
            );
        }
    }

    if requested_out_ms > requested_in_ms {
        let rx0 = ms_to_x(requested_in_ms).clamp(rect.left(), rect.right());
        let rx1 = ms_to_x(requested_out_ms).clamp(rect.left(), rect.right());
        let sel_rect = egui::Rect::from_min_max(
            egui::pos2(rx0, rect.top()),
            egui::pos2(rx1, rect.bottom()),
        );
        painter.rect_filled(
            sel_rect,
            0.0,
            egui::Color32::from_rgba_unmultiplied(60, 150, 240, 42),
        );
        painter.line_segment(
            [egui::pos2(rx0, rect.top()), egui::pos2(rx0, rect.bottom())],
            egui::Stroke::new(2.5_f32, egui::Color32::from_rgb(85, 175, 255)),
        );
        painter.line_segment(
            [egui::pos2(rx1, rect.top()), egui::pos2(rx1, rect.bottom())],
            egui::Stroke::new(2.5_f32, egui::Color32::from_rgb(85, 175, 255)),
        );
    }

    // 4) Linha de scrub atual.
    let scrub_x = ms_to_x(timeline.scrub_ms).clamp(rect.left(), rect.right());
    painter.line_segment(
        [egui::pos2(scrub_x, rect.top()), egui::pos2(scrub_x, rect.bottom())],
        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(245, 245, 245)),
    );

    // 5) Hover Frame Preview: mostra a miniatura 160×90 mais próxima, horário real e distância Δ ms.
    if let Some(hover_ms) = timeline.hover_ms {
        let hx = ms_to_x(hover_ms).clamp(rect.left(), rect.right());
        painter.line_segment(
            [egui::pos2(hx, rect.top()), egui::pos2(hx, rect.bottom())],
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 140)),
        );
        if let Some(nearest) = find_nearest_thumbnail(&timeline.thumbnails, hover_ms) {
            let preview_w = 160.0f32;
            let preview_h = 90.0f32;
            let box_x = (hx - preview_w * 0.5).clamp(rect.left() + 4.0, (rect.right() - preview_w - 4.0).max(rect.left() + 4.0));
            let box_rect = egui::Rect::from_min_size(
                egui::pos2(box_x, rect.top() + 6.0),
                egui::vec2(preview_w, preview_h + 22.0),
            );
            painter.rect_filled(box_rect, 4.0, egui::Color32::from_rgba_unmultiplied(15, 18, 24, 235));
            let img_rect = egui::Rect::from_min_size(box_rect.min, egui::vec2(preview_w, preview_h));
            if let Some(cached) = preview_mgr.get_texture(nearest.descriptor.thumbnail_id) {
                painter.image(
                    cached.texture.id(),
                    img_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            } else {
                painter.text(
                    img_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    "Carregando 160×90...",
                    egui::FontId::proportional(11.0),
                    egui::Color32::LIGHT_GRAY,
                );
            }
            painter.text(
                egui::pos2(box_rect.left() + 6.0, box_rect.bottom() - 11.0),
                egui::Align2::LEFT_CENTER,
                format!(
                    "Thumb {} (Δ {:+} ms)",
                    format_ms_short(nearest.descriptor.timestamp_ms),
                    nearest.signed_delta_ms
                ),
                egui::FontId::proportional(11.0),
                egui::Color32::WHITE,
            );
        }
    }

    // 6) Controles precisos das alças In/Out e Scrub.
    ui.add_space(4.0);
    let mut in_val = requested_in_ms.clamp(min_ms, max_ms.saturating_sub(1));
    let mut out_val = requested_out_ms.clamp(in_val.saturating_add(1).min(max_ms), max_ms);
    let mut sel_changed = false;

    ui.horizontal_wrapped(|ui| {
        ui.label("Scrub:");
        ui.add(egui::Slider::new(&mut timeline.scrub_ms, min_ms..=max_ms).suffix(" ms"));
        if ui.button("Marcar In").clicked() {
            in_val = timeline.scrub_ms.min(out_val.saturating_sub(100));
            sel_changed = true;
        }
        if ui.button("Marcar Out").clicked() {
            out_val = timeline.scrub_ms.max(in_val.saturating_add(100)).min(max_ms);
            sel_changed = true;
        }
        ui.separator();
        ui.label("In (ms):");
        if ui
            .add(egui::DragValue::new(&mut in_val).speed(100.0).range(min_ms..=max_ms.saturating_sub(1)))
            .changed()
        {
            if out_val <= in_val {
                out_val = (in_val + 1_000).min(max_ms);
            }
            sel_changed = true;
        }
        ui.label("Out (ms):");
        if ui
            .add(egui::DragValue::new(&mut out_val).speed(100.0).range(in_val.saturating_add(1)..=max_ms))
            .changed()
        {
            sel_changed = true;
        }
    });

    if sel_changed && out_val > in_val {
        events.push(TimelineUiEvent::SelectionChanged {
            session_id: active_sid,
            game_name,
            in_ms: in_val,
            out_ms: out_val,
        });
    }

    events
}
