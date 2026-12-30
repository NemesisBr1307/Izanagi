use crate::ipc::protocol::ThumbnailDescriptor;
use crate::store::index::{TimelineCursor, TimelineSegmentEntry};
use crate::ui::preview::PreviewTextureManager;
use eframe::egui;
use std::collections::BTreeMap;
use std::time::Instant;

/// Limite padrão de segmentos por página IPC `QueryTimeline` (seção 4: até 500 por consulta).
pub const DEFAULT_TIMELINE_PAGE_LIMIT: u32 = 250;
/// Zoom inicial em milissegundos por pixel na faixa da linha do tempo.
pub const DEFAULT_ZOOM_MS_PER_PX: f64 = 120.0;
pub const MIN_ZOOM_MS_PER_PX: f64 = 10.0;
pub const MAX_ZOOM_MS_PER_PX: f64 = 6_000.0;
/// Duração mínima de um corte ao arrastar as alças In/Out (500 ms).
pub const MIN_TRIM_DURATION_MS: u64 = 500;
/// Duração padrão do clipe criado pelo botão `Selecionar clipe` (tecla `C`): 30 s.
pub const DEFAULT_CLIP_SELECTION_MS: u64 = 30_000;
/// Largura mínima de hitbox independente para cada alça de corte (`In` / `Out`) em pixels.
pub const MIN_TRIM_HANDLE_HIT_PX: f32 = 16.0_f32;
/// Limite de lacuna entre segmentos do mesmo run acima do qual tratamos como pausa visual.
const GAP_THRESHOLD_MS: u64 = 1_500;

/// Converte RGB `0x00RRGGBB` determinístico do SQLite (`games.color_rgb`) em `egui::Color32`.
pub fn color32_from_rgb(rgb: u32) -> egui::Color32 {
    egui::Color32::from_rgb(
        ((rgb >> 16) & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        (rgb & 0xFF) as u8,
    )
}

/// Formata tempo de mídia em relógio legível (`MM:SS`, `MM:SS.d`, `HH:MM:SS` ou `HH:MM:SS.d`),
/// nunca expondo milissegundos crus na interface.
pub fn format_timeline_clock(ms: u64, with_tenths: bool) -> String {
    let total_secs = ms / 1_000;
    let tenths = (ms % 1_000) / 100;
    let hours = total_secs / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;

    if hours > 0 {
        if with_tenths {
            format!("{hours:02}:{mins:02}:{secs:02}.{tenths}")
        } else {
            format!("{hours:02}:{mins:02}:{secs:02}")
        }
    } else if with_tenths {
        format!("{mins:02}:{secs:02}.{tenths}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// Formata duração humana compacta (`30s`, `1m02s`, `1h05m10s`).
pub fn format_duration_compact(ms: u64) -> String {
    let total_secs = (ms + 500) / 1_000;
    let hours = total_secs / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;

    if hours > 0 {
        format!("{hours}h{mins:02}m{secs:02}s")
    } else if mins > 0 {
        format!("{mins}m{secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Formata tamanho em bytes no padrão pt-BR (`62,7 MB`, `1,24 GB`).
pub fn format_bytes_pt_br(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1_000_000_000.0).replace('.', ",")
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0).replace('.', ",")
    } else if bytes >= 1_000 {
        format!("{:.0} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

/// Resumo humano único exibido ao lado de `Exportar Clipe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrimSummaryText {
    pub main_line: String,
    pub preroll_note: Option<String>,
}

/// Constrói o resumo limpo da seleção de corte (ex.: `Corte: 01:51 -> 02:53 (1m02s) · ~62,7 MB`)
/// e a nota discreta de pré-roll IDR quando o corte sem recodificação começa antes do ponto pedido.
pub fn format_trim_summary(
    requested_in_ms: u64,
    requested_out_ms: u64,
    snapped_in_ms: Option<u64>,
    estimated_bytes: Option<u64>,
) -> TrimSummaryText {
    let duration_ms = requested_out_ms.saturating_sub(requested_in_ms);
    let base = format!(
        "Corte: {} -> {} ({})",
        format_timeline_clock(requested_in_ms, false),
        format_timeline_clock(requested_out_ms, false),
        format_duration_compact(duration_ms),
    );
    let main_line = match estimated_bytes {
        Some(bytes) if bytes > 0 => format!("{base} · ~{}", format_bytes_pt_br(bytes)),
        _ => base,
    };

    let preroll_note = snapped_in_ms.and_then(|actual_in| {
        let diff_ms = requested_in_ms.saturating_sub(actual_in);
        if diff_ms >= 100 {
            let secs = format!("{:.1}", diff_ms as f64 / 1_000.0).replace('.', ",");
            Some(format!("início real -{secs} s para corte sem recodificar"))
        } else {
            None
        }
    });

    TrimSummaryText {
        main_line,
        preroll_note,
    }
}

/// Aplica arraste da alça esquerda (In), garantindo `min_ms <= in_ms < out_ms <= max_ms`
/// e respeitando a duração mínima do corte.
pub fn apply_trim_in_drag(
    proposed_in_ms: u64,
    current_out_ms: u64,
    min_ms: u64,
    max_ms: u64,
) -> (u64, u64) {
    if max_ms <= min_ms {
        return (min_ms, max_ms);
    }
    let total = max_ms.saturating_sub(min_ms);
    let min_span = MIN_TRIM_DURATION_MS.min(total).max(1);
    let out_clamped = current_out_ms.clamp(min_ms.saturating_add(min_span), max_ms);
    let max_in = out_clamped.saturating_sub(min_span).max(min_ms);
    let in_clamped = proposed_in_ms.clamp(min_ms, max_in);
    (in_clamped, out_clamped)
}

/// Aplica arraste da alça direita (Out), garantindo `min_ms <= in_ms < out_ms <= max_ms`
/// e respeitando a duração mínima do corte.
pub fn apply_trim_out_drag(
    current_in_ms: u64,
    proposed_out_ms: u64,
    min_ms: u64,
    max_ms: u64,
) -> (u64, u64) {
    if max_ms <= min_ms {
        return (min_ms, max_ms);
    }
    let total = max_ms.saturating_sub(min_ms);
    let min_span = MIN_TRIM_DURATION_MS.min(total).max(1);
    let in_clamped = current_in_ms.clamp(min_ms, max_ms.saturating_sub(min_span));
    let min_out = in_clamped.saturating_add(min_span).min(max_ms);
    let out_clamped = proposed_out_ms.clamp(min_out, max_ms);
    (in_clamped, out_clamped)
}

/// Desloca todo o intervalo `[orig_in_ms, orig_out_ms]` mantendo exatamente a duração original
/// dentro dos limites `[min_ms, max_ms]` da sessão.
pub fn apply_trim_range_shift(
    delta_ms: i64,
    orig_in_ms: u64,
    orig_out_ms: u64,
    min_ms: u64,
    max_ms: u64,
) -> (u64, u64) {
    if max_ms <= min_ms {
        return (min_ms, max_ms);
    }
    let total = max_ms.saturating_sub(min_ms);
    let span = orig_out_ms
        .saturating_sub(orig_in_ms)
        .clamp(1, total);
    let base_in = orig_in_ms.clamp(min_ms, max_ms.saturating_sub(span));
    let max_in = max_ms.saturating_sub(span);

    let shifted_in = if delta_ms >= 0 {
        base_in.saturating_add(delta_ms as u64).min(max_in)
    } else {
        base_in
            .saturating_sub(delta_ms.unsigned_abs())
            .max(min_ms)
    };
    (shifted_in, shifted_in.saturating_add(span))
}

/// Cria uma seleção de clipe de duração `clip_duration_ms` centralizada no `playhead_ms`,
/// ajustando nas bordas `[min_ms, max_ms]` sem perder a duração solicitada sempre que couber.
pub fn create_clip_around_playhead(
    playhead_ms: u64,
    min_ms: u64,
    max_ms: u64,
    clip_duration_ms: u64,
) -> (u64, u64) {
    if max_ms <= min_ms {
        return (min_ms, max_ms);
    }
    let total = max_ms.saturating_sub(min_ms);
    let min_span = MIN_TRIM_DURATION_MS.min(total).max(1);
    let dur = clip_duration_ms.clamp(min_span, total);
    let ph = playhead_ms.clamp(min_ms, max_ms);
    let half = dur / 2;

    let mut in_ms = ph.saturating_sub(half).max(min_ms);
    let mut out_ms = in_ms.saturating_add(dur);
    if out_ms > max_ms {
        out_ms = max_ms;
        in_ms = max_ms.saturating_sub(dur).max(min_ms);
    }
    if out_ms <= in_ms {
        out_ms = in_ms.saturating_add(1).min(max_ms);
    }
    (in_ms, out_ms)
}

/// Calcula os intervalos horizontais `[left, right]` de hitbox das alças `In` e `Out`,
/// garantindo largura mínima `min_hit_w` (>= 16 px) e **zero sobreposição** mesmo quando
/// a sessão está com zoom afastado e o trecho selecionado tem poucos pixels de largura.
pub fn compute_trim_handle_hitboxes(
    in_x: f32,
    out_x: f32,
    min_hit_w: f32,
) -> ((f32, f32), (f32, f32)) {
    let hit_w = min_hit_w.max(4.0_f32);
    let half = hit_w * 0.5_f32;
    if out_x - in_x < hit_w {
        let mid = (in_x + out_x) * 0.5_f32;
        ((mid - hit_w, mid), (mid, mid + hit_w))
    } else {
        ((in_x - half, in_x + half), (out_x - half, out_x + half))
    }
}

/// Aplica zoom ancorado em `anchor_x_rel` (pixels relativos à borda esquerda da faixa),
/// preservando o instante visual sob o cursor do mouse.
pub fn zoom_around_anchor_px(
    current_zoom: f64,
    current_scroll_ms: u64,
    total_visual_ms: u64,
    viewport_w: f32,
    anchor_x_rel: f32,
    factor: f64,
) -> (f64, u64) {
    let vw = viewport_w.max(1.0_f32);
    let anchor_x = anchor_x_rel.clamp(0.0_f32, vw) as f64;
    let anchor_vis = current_scroll_ms.saturating_add((anchor_x * current_zoom).round() as u64);
    let new_zoom = (current_zoom * factor).clamp(MIN_ZOOM_MS_PER_PX, MAX_ZOOM_MS_PER_PX);
    let new_offset = (anchor_x * new_zoom).round() as u64;
    let visible_span = (vw as f64 * new_zoom) as u64;
    let max_scroll = total_visual_ms.saturating_sub(visible_span);
    let new_scroll = anchor_vis.saturating_sub(new_offset).min(max_scroll);
    (new_zoom, new_scroll)
}

/// Estima em RAM o tamanho aproximado (em bytes) da seleção `[in_ms, out_ms]` a partir dos
/// `size_bytes` dos segmentos carregados na timeline — zero IPC ou I/O de disco durante edição.
pub fn estimate_selection_bytes_local(
    entries: &[TimelineSegmentEntry],
    session_id: i64,
    in_ms: u64,
    out_ms: u64,
) -> Option<u64> {
    if out_ms <= in_ms {
        return None;
    }
    let mut total_bytes: u128 = 0;
    let mut matched = false;
    for entry in entries {
        let seg = &entry.segment;
        if seg.session_id != session_id {
            continue;
        }
        if seg.end_ms <= in_ms || seg.start_ms >= out_ms {
            continue;
        }
        matched = true;
        let seg_dur = seg.end_ms.saturating_sub(seg.start_ms).max(1) as u128;
        let ov_start = seg.start_ms.max(in_ms);
        let ov_end = seg.end_ms.min(out_ms);
        let ov_dur = ov_end.saturating_sub(ov_start) as u128;
        total_bytes =
            total_bytes.saturating_add(u128::from(seg.size_bytes).saturating_mul(ov_dur) / seg_dur);
    }
    if matched && total_bytes > 0 {
        Some(total_bytes.min(u128::from(u64::MAX)) as u64)
    } else {
        None
    }
}

/// Trecho gravado contínuo dentro do mapa visual da timeline (escala 1:1 com tempo real).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualRunSpan {
    pub run_no: u32,
    pub media_start_ms: u64,
    pub media_end_ms: u64,
    pub visual_start_ms: u64,
    pub visual_end_ms: u64,
}

/// Marcador compacto de pausa/lacuna entre trechos gravados (comprime pausas longas
/// para nunca esmagar as miniaturas da timeline em um bloco gigante).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualGapMarker {
    pub prev_run_no: u32,
    pub next_run_no: u32,
    pub media_start_ms: u64,
    pub media_end_ms: u64,
    pub visual_start_ms: u64,
    pub visual_end_ms: u64,
    pub real_gap_ms: u64,
}

/// Mapeamento bidirecional determinístico entre tempo real de mídia (`media_ms`) e tempo visual
/// exibido na barra da timeline (`visual_ms`).
///
/// Trechos gravados ocupam 1:1 de sua duração real; pausas entre `run_no` (ex.: jogo minimizado)
/// são comprimidas a marcadores estreitos e discretos com tooltip informativo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TimelineVisualMap {
    runs: Vec<VisualRunSpan>,
    gaps: Vec<VisualGapMarker>,
    total_visual_ms: u64,
    total_recorded_ms: u64,
    min_media_ms: u64,
    max_media_ms: u64,
}

impl TimelineVisualMap {
    pub fn from_entries(entries: &[&TimelineSegmentEntry]) -> Self {
        let spans: Vec<(u32, u64, u64)> = entries
            .iter()
            .map(|e| (e.segment.run_no, e.segment.start_ms, e.segment.end_ms))
            .collect();
        Self::from_spans(&spans)
    }

    /// Constrói o mapa a partir de tuplas `(run_no, start_ms, end_ms)`.
    pub fn from_spans(spans: &[(u32, u64, u64)]) -> Self {
        if spans.is_empty() {
            return Self::default();
        }
        let mut sorted = spans.to_vec();
        sorted.sort_by_key(|&(run_no, start, end)| (start, end, run_no));

        // 1) Agrupa segmentos contínuos em runs reais.
        let mut raw_runs: Vec<(u32, u64, u64)> = Vec::new();
        for (run_no, start_ms, end_ms) in sorted {
            let eff_end = end_ms.max(start_ms.saturating_add(1));
            if let Some(last) = raw_runs.last_mut() {
                let same_run = last.0 == run_no;
                let contiguous = start_ms <= last.2.saturating_add(GAP_THRESHOLD_MS);
                if same_run && contiguous {
                    last.2 = last.2.max(eff_end);
                    continue;
                }
            }
            raw_runs.push((run_no, start_ms, eff_end));
        }

        let min_media_ms = raw_runs.first().map(|r| r.1).unwrap_or(0);
        let max_media_ms = raw_runs.last().map(|r| r.2).unwrap_or(min_media_ms);
        let total_recorded_ms: u64 = raw_runs
            .iter()
            .map(|r| r.2.saturating_sub(r.1))
            .sum::<u64>()
            .max(1);

        let gap_count = raw_runs.len().saturating_sub(1) as u64;
        // Garante que TODAS as pausas somadas nunca consumam mais do que ~10% da barra visual,
        // mantendo miniaturas legíveis mesmo com pausas de dezenas de minutos.
        let max_total_gap_budget = (total_recorded_ms / 10).max(500);
        let per_gap_cap = if gap_count > 0 {
            (max_total_gap_budget / gap_count).clamp(250, 2_200)
        } else {
            0
        };

        let mut runs = Vec::with_capacity(raw_runs.len());
        let mut gaps = Vec::with_capacity(gap_count as usize);
        let mut visual_cursor: u64 = 0;

        for (idx, &(run_no, start_ms, end_ms)) in raw_runs.iter().enumerate() {
            if idx > 0 {
                let (prev_run, _, prev_end) = raw_runs[idx - 1];
                if start_ms > prev_end {
                    let real_gap_ms = start_ms - prev_end;
                    let visual_gap = real_gap_ms.min(per_gap_cap).max(120);
                    let v0 = visual_cursor;
                    let v1 = visual_cursor.saturating_add(visual_gap);
                    gaps.push(VisualGapMarker {
                        prev_run_no: prev_run,
                        next_run_no: run_no,
                        media_start_ms: prev_end,
                        media_end_ms: start_ms,
                        visual_start_ms: v0,
                        visual_end_ms: v1,
                        real_gap_ms,
                    });
                    visual_cursor = v1;
                }
            }
            let dur = end_ms.saturating_sub(start_ms).max(1);
            let v0 = visual_cursor;
            let v1 = visual_cursor.saturating_add(dur);
            runs.push(VisualRunSpan {
                run_no,
                media_start_ms: start_ms,
                media_end_ms: end_ms,
                visual_start_ms: v0,
                visual_end_ms: v1,
            });
            visual_cursor = v1;
        }

        Self {
            runs,
            gaps,
            total_visual_ms: visual_cursor.max(1),
            total_recorded_ms,
            min_media_ms,
            max_media_ms,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    pub fn runs(&self) -> &[VisualRunSpan] {
        &self.runs
    }

    pub fn gaps(&self) -> &[VisualGapMarker] {
        &self.gaps
    }

    pub fn total_visual_ms(&self) -> u64 {
        self.total_visual_ms
    }

    pub fn total_recorded_ms(&self) -> u64 {
        self.total_recorded_ms
    }

    pub fn min_media_ms(&self) -> u64 {
        self.min_media_ms
    }

    pub fn max_media_ms(&self) -> u64 {
        self.max_media_ms
    }

    pub fn media_to_visual_ms(&self, media_ms: u64) -> u64 {
        if self.runs.is_empty() {
            return 0;
        }
        if media_ms <= self.min_media_ms {
            return 0;
        }
        if media_ms >= self.max_media_ms {
            return self.total_visual_ms;
        }
        for run in &self.runs {
            if media_ms >= run.media_start_ms && media_ms <= run.media_end_ms {
                return run
                    .visual_start_ms
                    .saturating_add(media_ms - run.media_start_ms);
            }
        }
        for gap in &self.gaps {
            if media_ms >= gap.media_start_ms && media_ms <= gap.media_end_ms {
                let real_span = gap.real_gap_ms.max(1);
                let vis_span = gap.visual_end_ms.saturating_sub(gap.visual_start_ms);
                let frac = (media_ms - gap.media_start_ms) as f64 / real_span as f64;
                return gap
                    .visual_start_ms
                    .saturating_add((frac * vis_span as f64).round() as u64);
            }
        }
        self.total_visual_ms
    }

    pub fn visual_to_media_ms(&self, visual_ms: u64) -> u64 {
        if self.runs.is_empty() {
            return 0;
        }
        if visual_ms == 0 {
            return self.min_media_ms;
        }
        if visual_ms >= self.total_visual_ms {
            return self.max_media_ms;
        }
        for run in &self.runs {
            if visual_ms >= run.visual_start_ms && visual_ms <= run.visual_end_ms {
                return run
                    .media_start_ms
                    .saturating_add(visual_ms - run.visual_start_ms);
            }
        }
        for gap in &self.gaps {
            if visual_ms >= gap.visual_start_ms && visual_ms <= gap.visual_end_ms {
                let vis_span = gap.visual_end_ms.saturating_sub(gap.visual_start_ms).max(1);
                let frac = (visual_ms - gap.visual_start_ms) as f64 / vis_span as f64;
                return gap
                    .media_start_ms
                    .saturating_add((frac * gap.real_gap_ms as f64).round() as u64);
            }
        }
        self.max_media_ms
    }
}

/// Análise de cruzamento de pausas (`Paused(A)` / múltiplos `run_no`) dentro de uma seleção `[in_ms, out_ms)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauseCrossingAnalysis {
    pub run_count: usize,
    pub deliberate_pause_count: usize,
    pub compacted_pause_ms: u64,
    pub requires_split_fallback: bool,
}

/// Inspeciona os segmentos carregados da sessão para detectar pausas deliberadas no intervalo selecionado.
pub fn analyze_selection_pauses(
    entries: &[TimelineSegmentEntry],
    session_id: i64,
    in_ms: u64,
    out_ms: u64,
) -> PauseCrossingAnalysis {
    if out_ms <= in_ms {
        return PauseCrossingAnalysis::default();
    }

    let mut runs: BTreeMap<u32, (u64, u64, String)> = BTreeMap::new();
    for entry in entries {
        let seg = &entry.segment;
        if seg.session_id != session_id {
            continue;
        }
        if seg.end_ms <= in_ms || seg.start_ms >= out_ms {
            continue;
        }
        runs.entry(seg.run_no)
            .and_modify(|(min_s, max_e, _)| {
                *min_s = (*min_s).min(seg.start_ms);
                *max_e = (*max_e).max(seg.end_ms);
            })
            .or_insert((seg.start_ms, seg.end_ms, seg.break_reason.clone()));
    }

    let run_list: Vec<(u32, u64, u64, String)> = runs
        .into_iter()
        .map(|(r, (s, e, br))| (r, s, e, br))
        .collect();
    if run_list.len() <= 1 {
        return PauseCrossingAnalysis {
            run_count: run_list.len(),
            deliberate_pause_count: 0,
            compacted_pause_ms: 0,
            requires_split_fallback: false,
        };
    }

    let mut compacted_pause_ms = 0u64;
    let mut requires_split_fallback = false;
    for pair in run_list.windows(2) {
        let (_, _, prev_end, _) = &pair[0];
        let (_, next_start, _, next_break) = &pair[1];
        compacted_pause_ms = compacted_pause_ms.saturating_add(next_start.saturating_sub(*prev_end));
        if next_break != "focus" {
            requires_split_fallback = true;
        }
    }

    PauseCrossingAnalysis {
        run_count: run_list.len(),
        deliberate_pause_count: run_list.len().saturating_sub(1),
        compacted_pause_ms,
        requires_split_fallback,
    }
}

/// Modo de arraste ativo no editor visual da timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimelineDragMode {
    #[default]
    None,
    Playhead,
    TrimIn,
    TrimOut,
    TrimRange {
        grab_visual_ms: u64,
        orig_in_ms: u64,
        orig_out_ms: u64,
    },
}

/// Estado local da linha do tempo paginada na interface `--ui`.
#[derive(Debug, Clone)]
pub struct TimelineState {
    pub window_start_utc_ms: i64,
    pub window_end_utc_ms: i64,
    pub page_limit: u32,
    pub entries: Vec<TimelineSegmentEntry>,
    pub next_cursor: Option<TimelineCursor>,
    pub has_more: bool,
    pub selected_session_id: Option<i64>,
    pub thumbnails: Vec<ThumbnailDescriptor>,
    /// Escala em milissegundos visuais por pixel.
    pub zoom_ms_per_px: f64,
    /// Deslocamento horizontal em milissegundos visuais a partir do início da sessão.
    pub scroll_start_ms: u64,
    /// Posição atual do playhead em tempo real de mídia (`media_ms`).
    pub playhead_ms: u64,
    pub drag_mode: TimelineDragMode,
    /// Sessão em que o usuário já navegou/deu zoom/editou; protege contra reset automático durante gravação ao vivo.
    pub user_interacted_session: Option<i64>,
    /// Indica arraste ativo na barra horizontal de pan (habilita debounce/cancelamento de miniaturas).
    pub is_pan_dragging: bool,
    /// Instante da última alteração de zoom/pan para debounce de prefetch de miniaturas.
    pub last_viewport_change_at: Option<Instant>,
    /// Última largura conhecida da faixa da timeline em pixels.
    pub last_viewport_width_px: f32,
    pan_drag_grab_offset_px: Option<f32>,
    /// Marca quando a sessão recém-selecionada ainda precisa de auto-fit inicial.
    needs_auto_fit: bool,
}

impl TimelineState {
    pub fn new(now_utc_ms: i64) -> Self {
        let two_hours_ms = 2 * 60 * 60 * 1_000;
        Self {
            window_start_utc_ms: now_utc_ms.saturating_sub(two_hours_ms),
            window_end_utc_ms: now_utc_ms.saturating_add(60_000),
            page_limit: DEFAULT_TIMELINE_PAGE_LIMIT,
            entries: Vec::new(),
            next_cursor: None,
            has_more: false,
            selected_session_id: None,
            thumbnails: Vec::new(),
            zoom_ms_per_px: DEFAULT_ZOOM_MS_PER_PX,
            scroll_start_ms: 0,
            playhead_ms: 0,
            drag_mode: TimelineDragMode::None,
            user_interacted_session: None,
            is_pan_dragging: false,
            last_viewport_change_at: None,
            last_viewport_width_px: 960.0_f32,
            pan_drag_grab_offset_px: None,
            needs_auto_fit: true,
        }
    }

    pub fn is_dragging(&self) -> bool {
        !matches!(self.drag_mode, TimelineDragMode::None) || self.is_pan_dragging
    }

    pub fn is_dragging_trim(&self) -> bool {
        matches!(
            self.drag_mode,
            TimelineDragMode::TrimIn
                | TimelineDragMode::TrimOut
                | TimelineDragMode::TrimRange { .. }
        )
    }

    pub fn mark_user_interacted(&mut self, session_id: i64) {
        self.user_interacted_session = Some(session_id);
    }

    pub fn has_user_interacted(&self, session_id: i64) -> bool {
        self.user_interacted_session == Some(session_id)
    }

    pub fn clear_entries(&mut self) {
        self.entries.clear();
        self.next_cursor = None;
        self.has_more = false;
        self.thumbnails.clear();
        self.drag_mode = TimelineDragMode::None;
        self.is_pan_dragging = false;
        self.pan_drag_grab_offset_px = None;
    }

    /// Anexa uma página retornada por `QueryTimeline` evitando duplicatas por `segment_id`.
    pub fn append_page(
        &mut self,
        items: Vec<TimelineSegmentEntry>,
        next_cursor: Option<TimelineCursor>,
        has_more: bool,
    ) {
        for item in items {
            if !self
                .entries
                .iter()
                .any(|e| e.segment.segment_id == item.segment.segment_id)
            {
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
                // Abre no fim do último segmento já selado (`ready`), nunca tentando abrir arquivo em escrita.
                self.playhead_ms = last.segment.end_ms;
                self.scroll_start_ms = 0;
                self.user_interacted_session = None;
                self.needs_auto_fit = true;
            }
        }
    }

    /// Lista sessões distintas presentes na janela carregada (`session_id`, `game_display_name`, `color_rgb`, `seg_count`).
    pub fn distinct_sessions(&self) -> Vec<(i64, String, u32, usize)> {
        let mut map: BTreeMap<i64, (String, u32, usize)> = BTreeMap::new();
        for e in &self.entries {
            map.entry(e.segment.session_id)
                .and_modify(|(_, _, c)| *c += 1)
                .or_insert_with(|| (e.game_display_name.clone(), e.game_color_rgb, 1));
        }
        map.into_iter()
            .map(|(sid, (name, color, count))| (sid, name, color, count))
            .collect()
    }

    /// Retorna segmentos da sessão selecionada ordenados por `(start_ms, seq)`.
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
        let segs = self.session_entries(session_id);
        let min_ms = segs.iter().map(|e| e.segment.start_ms).min()?;
        let max_ms = segs.iter().map(|e| e.segment.end_ms).max()?;
        Some((min_ms, max_ms))
    }

    pub fn selected_visual_map(&self) -> TimelineVisualMap {
        let Some(sid) = self.selected_session_id else {
            return TimelineVisualMap::default();
        };
        let segs = self.session_entries(sid);
        TimelineVisualMap::from_entries(&segs)
    }

    /// Calcula o intervalo de mídia `[vis_from_ms, vis_to_ms]` visível na viewport atual.
    pub fn visible_range_ms(&self, viewport_width_px: f32) -> (u64, u64) {
        let map = self.selected_visual_map();
        if map.is_empty() {
            let span_ms = (viewport_width_px.max(120.0_f32) as f64 * self.zoom_ms_per_px) as u64;
            return (
                self.scroll_start_ms,
                self.scroll_start_ms.saturating_add(span_ms.max(1_000)),
            );
        }
        let vis_span = (viewport_width_px.max(120.0_f32) as f64 * self.zoom_ms_per_px) as u64;
        let vis_from = self.scroll_start_ms.min(map.total_visual_ms());
        let vis_to = vis_from
            .saturating_add(vis_span.max(1_000))
            .min(map.total_visual_ms());
        (
            map.visual_to_media_ms(vis_from),
            map.visual_to_media_ms(vis_to),
        )
    }

    /// Ajusta zoom e scroll para enquadrar toda a sessão selecionada (com pausas já comprimidas).
    pub fn fit_selected_session(&mut self, viewport_width_px: f32) {
        let map = self.selected_visual_map();
        if map.is_empty() {
            return;
        }
        let span = map.total_visual_ms().max(1_000) as f64;
        let avail = (viewport_width_px.max(240.0_f32) - 24.0_f32).max(200.0_f32) as f64;
        self.zoom_ms_per_px = (span / avail).clamp(MIN_ZOOM_MS_PER_PX, MAX_ZOOM_MS_PER_PX);
        self.scroll_start_ms = 0;
        self.needs_auto_fit = false;
    }

    /// Dá zoom suave para enquadrar o intervalo de corte `[in_ms, out_ms]` com folga confortável
    /// (~55% da largura visível), facilitando o ajuste fino das alças In/Out em sessões longas.
    pub fn focus_range(&mut self, in_ms: u64, out_ms: u64, viewport_width_px: f32) {
        let map = self.selected_visual_map();
        if map.is_empty() || out_ms <= in_ms {
            return;
        }
        let avail = viewport_width_px.max(240.0_f32) as f64;
        let v_in = map.media_to_visual_ms(in_ms);
        let v_out = map.media_to_visual_ms(out_ms);
        let clip_vis = v_out.saturating_sub(v_in).max(1_000) as f64;
        let fit_zoom = (map.total_visual_ms().max(1_000) as f64 / (avail - 24.0).max(200.0))
            .clamp(MIN_ZOOM_MS_PER_PX, MAX_ZOOM_MS_PER_PX);
        let target_zoom = (clip_vis / (avail * 0.55))
            .min(fit_zoom)
            .clamp(MIN_ZOOM_MS_PER_PX, MAX_ZOOM_MS_PER_PX);
        self.zoom_ms_per_px = target_zoom;
        let vis_span = (avail * self.zoom_ms_per_px) as u64;
        let clip_center = v_in.saturating_add(v_out.saturating_sub(v_in) / 2);
        let max_scroll = map.total_visual_ms().saturating_sub(vis_span);
        self.scroll_start_ms = clip_center.saturating_sub(vis_span / 2).min(max_scroll);
        self.needs_auto_fit = false;
        self.last_viewport_change_at = Some(Instant::now());
    }

    pub fn mark_session_changed(&mut self) {
        self.scroll_start_ms = 0;
        self.needs_auto_fit = true;
        self.drag_mode = TimelineDragMode::None;
        self.user_interacted_session = None;
        self.is_pan_dragging = false;
        self.pan_drag_grab_offset_px = None;
    }

    /// Garante que o playhead continue visível durante reprodução contínua (auto-scroll suave).
    pub fn ensure_playhead_visible(&mut self, viewport_width_px: f32) {
        let map = self.selected_visual_map();
        if map.is_empty() {
            return;
        }
        let ph_vis = map.media_to_visual_ms(self.playhead_ms);
        let vis_span = (viewport_width_px.max(200.0_f32) as f64 * self.zoom_ms_per_px) as u64;
        let vis_end = self.scroll_start_ms.saturating_add(vis_span);
        if ph_vis < self.scroll_start_ms || ph_vis > vis_end {
            let max_scroll = map.total_visual_ms().saturating_sub(vis_span);
            self.scroll_start_ms = ph_vis.saturating_sub(vis_span / 5).min(max_scroll);
        }
    }
}

/// Eventos de interação emitidos pela faixa interativa da linha do tempo.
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
        drag_finished: bool,
    },
    PlayheadScrubbed {
        session_id: i64,
        playhead_ms: u64,
        drag_finished: bool,
    },
}

/// Renderiza a faixa da linha do tempo estilo editor de vídeo / Steam Game Recording:
/// régua de tempo limpa (`MM:SS` / `HH:MM:SS`), faixa contínua de miniaturas sem blocos amarelos
/// gigantes, marcadores estreitos de pausa, área de corte com alças laterais grossas arrastáveis
/// e playhead branco arrastável com marcador triangular no topo.
#[allow(clippy::too_many_arguments)]
pub fn render_timeline_panel(
    ui: &mut egui::Ui,
    timeline: &mut TimelineState,
    preview_mgr: &mut PreviewTextureManager,
    requested_in_ms: u64,
    requested_out_ms: u64,
    snapped_in_ms: Option<u64>,
    _snapped_out_ms: Option<u64>,
) -> Vec<TimelineUiEvent> {
    let mut events = Vec::new();

    let Some(sel_sid) = timeline.selected_session_id else {
        egui::Frame::group(ui.style())
            .fill(egui::Color32::from_rgb(18, 22, 30))
            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(42, 48, 62)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Nenhum segmento pronto nesta janela.");
                    if ui.small_button("Atualizar").clicked() {
                        events.push(TimelineUiEvent::ReloadWindow);
                    }
                    if timeline.has_more && ui.small_button("Carregar mais").clicked() {
                        events.push(TimelineUiEvent::LoadNextPage);
                    }
                });
            });
        return events;
    };

    let session_entries = timeline.session_entries(sel_sid);
    if session_entries.is_empty() {
        ui.label("Nenhum segmento carregado para esta sessão.");
        return events;
    }

    let game_name = session_entries[0].game_display_name.clone();
    let game_color = color32_from_rgb(session_entries[0].game_color_rgb);
    let visual_map = TimelineVisualMap::from_entries(&session_entries);
    let min_ms = visual_map.min_media_ms();
    let max_ms = visual_map.max_media_ms();
    let total_visual_ms = visual_map.total_visual_ms().max(1);

    let avail_w = ui.available_width().max(320.0_f32);
    timeline.last_viewport_width_px = avail_w;
    if timeline.needs_auto_fit {
        timeline.fit_selected_session(avail_w);
    }

    let mut zoom_changed = false;
    // Micro-barra superior discreta de zoom e paginação.
    ui.horizontal(|ui| {
        ui.small(
            egui::RichText::new(format!(
                "Duração gravada: {}",
                format_timeline_clock(visual_map.total_recorded_ms(), false)
            ))
            .color(egui::Color32::from_gray(175)),
        );
        if !visual_map.gaps().is_empty() {
            let total_pause: u64 = visual_map.gaps().iter().map(|g| g.real_gap_ms).sum();
            ui.small(
                egui::RichText::new(format!(
                    "· {} pausa(s) ({})",
                    visual_map.gaps().len(),
                    format_duration_compact(total_pause)
                ))
                .color(egui::Color32::from_rgb(225, 180, 75)),
            );
        }
        ui.small(
            egui::RichText::new("· Roda: zoom · Shift+Roda ou barra: mover")
                .color(egui::Color32::from_gray(125)),
        );

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("Ajustar")
                .on_hover_text("Enquadrar toda a sessão na linha do tempo")
                .clicked()
            {
                timeline.fit_selected_session(avail_w);
                timeline.mark_user_interacted(sel_sid);
                timeline.last_viewport_change_at = Some(Instant::now());
                zoom_changed = true;
            }
            if ui
                .small_button("+")
                .on_hover_text("Aproximar zoom (roda do mouse para cima)")
                .clicked()
            {
                let (nz, ns) = zoom_around_anchor_px(
                    timeline.zoom_ms_per_px,
                    timeline.scroll_start_ms,
                    total_visual_ms,
                    avail_w,
                    avail_w * 0.5_f32,
                    0.72,
                );
                timeline.zoom_ms_per_px = nz;
                timeline.scroll_start_ms = ns;
                timeline.mark_user_interacted(sel_sid);
                timeline.last_viewport_change_at = Some(Instant::now());
                zoom_changed = true;
            }
            if ui
                .small_button("-")
                .on_hover_text("Afastar zoom (roda do mouse para baixo)")
                .clicked()
            {
                let (nz, ns) = zoom_around_anchor_px(
                    timeline.zoom_ms_per_px,
                    timeline.scroll_start_ms,
                    total_visual_ms,
                    avail_w,
                    avail_w * 0.5_f32,
                    1.38,
                );
                timeline.zoom_ms_per_px = nz;
                timeline.scroll_start_ms = ns;
                timeline.mark_user_interacted(sel_sid);
                timeline.last_viewport_change_at = Some(Instant::now());
                zoom_changed = true;
            }
            if timeline.has_more && ui.small_button("Carregar mais").clicked() {
                events.push(TimelineUiEvent::LoadNextPage);
            }
        });
    });

    // Área principal da faixa do editor: régua (24 px) + barra de seleção/miniaturas (80 px).
    let strip_height = 104.0_f32;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(avail_w, strip_height),
        egui::Sense::click_and_drag(),
    );

    // Roda normal: zoom ancorado no cursor. Shift+Roda ou scroll horizontal: pan horizontal.
    if response.hovered() {
        let (scroll_delta, shift_held, pointer_pos) = ui.input(|i| {
            (
                i.smooth_scroll_delta,
                i.modifiers.shift,
                i.pointer.hover_pos(),
            )
        });
        if (shift_held && scroll_delta.y.abs() > 0.1_f32) || scroll_delta.x.abs() > 0.1_f32 {
            let delta_px = if scroll_delta.x.abs() > scroll_delta.y.abs() {
                -scroll_delta.x
            } else {
                -scroll_delta.y
            };
            let delta_ms = (delta_px as f64 * timeline.zoom_ms_per_px * 1.4).round() as i64;
            if delta_ms >= 0 {
                timeline.scroll_start_ms = timeline
                    .scroll_start_ms
                    .saturating_add(delta_ms as u64);
            } else {
                timeline.scroll_start_ms = timeline
                    .scroll_start_ms
                    .saturating_sub(delta_ms.unsigned_abs());
            }
            timeline.mark_user_interacted(sel_sid);
            timeline.last_viewport_change_at = Some(Instant::now());
            zoom_changed = true;
        } else if scroll_delta.y.abs() > 0.1_f32 {
            let anchor_x_rel = pointer_pos
                .map(|p| (p.x - rect.left()).clamp(0.0_f32, rect.width()))
                .unwrap_or(rect.width() * 0.5_f32);
            let factor = if scroll_delta.y > 0.0_f32 { 0.82 } else { 1.22 };
            let (nz, ns) = zoom_around_anchor_px(
                timeline.zoom_ms_per_px,
                timeline.scroll_start_ms,
                total_visual_ms,
                rect.width(),
                anchor_x_rel,
                factor,
            );
            timeline.zoom_ms_per_px = nz;
            timeline.scroll_start_ms = ns;
            timeline.mark_user_interacted(sel_sid);
            timeline.last_viewport_change_at = Some(Instant::now());
            zoom_changed = true;
        }
    }

    let visible_visual_span = (rect.width() as f64 * timeline.zoom_ms_per_px) as u64;
    let max_scroll_visual = total_visual_ms.saturating_sub(visible_visual_span);
    if zoom_changed || timeline.scroll_start_ms > max_scroll_visual {
        timeline.scroll_start_ms = timeline.scroll_start_ms.min(max_scroll_visual);
    }

    let scroll_start_ms = timeline.scroll_start_ms;
    let zoom_ms_per_px = timeline.zoom_ms_per_px;
    let vis_to_x = |vis_ms: u64| -> f32 {
        let rel = vis_ms as f64 - scroll_start_ms as f64;
        rect.left() + (rel / zoom_ms_per_px) as f32
    };
    let x_to_vis = |x: f32| -> u64 {
        let rel_px = (x - rect.left()).max(0.0_f32) as f64;
        scroll_start_ms
            .saturating_add((rel_px * zoom_ms_per_px).round() as u64)
            .min(total_visual_ms)
    };
    let media_to_x = |media_ms: u64| -> f32 { vis_to_x(visual_map.media_to_visual_ms(media_ms)) };
    let x_to_media = |x: f32| -> u64 {
        visual_map
            .visual_to_media_ms(x_to_vis(x))
            .clamp(min_ms, max_ms)
    };

    let ruler_rect = egui::Rect::from_min_max(
        rect.min,
        egui::pos2(rect.right(), rect.top() + 24.0_f32),
    );
    let track_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left(), ruler_rect.bottom()),
        rect.max,
    );
    let trim_bar_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left(), track_rect.top()),
        egui::pos2(rect.right(), track_rect.top() + 14.0_f32),
    );
    let thumb_band = egui::Rect::from_min_max(
        egui::pos2(rect.left(), trim_bar_rect.bottom()),
        egui::pos2(rect.right(), track_rect.bottom() - 4.0_f32),
    );

    let has_trim = requested_out_ms > requested_in_ms;
    let trim_in_x = media_to_x(requested_in_ms);
    let trim_out_x = media_to_x(requested_out_ms);
    let playhead_x = media_to_x(timeline.playhead_ms);

    // Hitboxes independentes (>= 16 px, zero sobreposição) restritas à faixa abaixo da régua:
    // clicar/arrastar na régua superior SEMPRE move o playhead!
    let ((in_x0, in_x1), (out_x0, out_x1)) =
        compute_trim_handle_hitboxes(trim_in_x, trim_out_x, MIN_TRIM_HANDLE_HIT_PX);
    let in_handle_hit = egui::Rect::from_min_max(
        egui::pos2(in_x0, track_rect.top()),
        egui::pos2(in_x1, track_rect.bottom()),
    );
    let out_handle_hit = egui::Rect::from_min_max(
        egui::pos2(out_x0, track_rect.top()),
        egui::pos2(out_x1, track_rect.bottom()),
    );
    let range_drag_hit = egui::Rect::from_min_max(
        egui::pos2(in_x1.min(out_x0), trim_bar_rect.top()),
        egui::pos2(out_x0.max(in_x1), trim_bar_rect.bottom() + 4.0_f32),
    );

    // Cursores contextuais intuitivos de editor de vídeo.
    if let Some(hover_pos) = response.hover_pos() {
        if ruler_rect.contains(hover_pos) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        } else if has_trim && (in_handle_hit.contains(hover_pos) || out_handle_hit.contains(hover_pos)) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        } else if has_trim && range_drag_hit.width() > 6.0_f32 && range_drag_hit.contains(hover_pos)
        {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        } else if rect.contains(hover_pos) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }

    // Início de interação (clique simples ou início de arraste).
    if response.drag_started() {
        if let Some(pos) = response.interact_pointer_pos() {
            timeline.mark_user_interacted(sel_sid);
            if ruler_rect.contains(pos) {
                timeline.drag_mode = TimelineDragMode::Playhead;
                let new_ph = x_to_media(pos.x);
                timeline.playhead_ms = new_ph;
                events.push(TimelineUiEvent::PlayheadScrubbed {
                    session_id: sel_sid,
                    playhead_ms: new_ph,
                    drag_finished: false,
                });
            } else if has_trim && in_handle_hit.contains(pos) {
                timeline.drag_mode = TimelineDragMode::TrimIn;
            } else if has_trim && out_handle_hit.contains(pos) {
                timeline.drag_mode = TimelineDragMode::TrimOut;
            } else if has_trim
                && range_drag_hit.width() > 6.0_f32
                && range_drag_hit.contains(pos)
            {
                timeline.drag_mode = TimelineDragMode::TrimRange {
                    grab_visual_ms: x_to_vis(pos.x),
                    orig_in_ms: requested_in_ms,
                    orig_out_ms: requested_out_ms,
                };
            } else {
                timeline.drag_mode = TimelineDragMode::Playhead;
                let new_ph = x_to_media(pos.x);
                timeline.playhead_ms = new_ph;
                events.push(TimelineUiEvent::PlayheadScrubbed {
                    session_id: sel_sid,
                    playhead_ms: new_ph,
                    drag_finished: false,
                });
            }
        }
    } else if response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            timeline.mark_user_interacted(sel_sid);
            let on_ruler = ruler_rect.contains(pos);
            if on_ruler
                || !has_trim
                || (!in_handle_hit.contains(pos)
                    && !out_handle_hit.contains(pos)
                    && !range_drag_hit.contains(pos))
            {
                let new_ph = x_to_media(pos.x);
                timeline.playhead_ms = new_ph;
                events.push(TimelineUiEvent::PlayheadScrubbed {
                    session_id: sel_sid,
                    playhead_ms: new_ph,
                    drag_finished: true,
                });
            }
        }
    }

    // Arraste contínuo com feedback imediato no frame atual.
    if response.dragged() {
        if let Some(pos) = response.interact_pointer_pos() {
            match timeline.drag_mode {
                TimelineDragMode::Playhead => {
                    let new_ph = x_to_media(pos.x);
                    if new_ph != timeline.playhead_ms {
                        timeline.playhead_ms = new_ph;
                        events.push(TimelineUiEvent::PlayheadScrubbed {
                            session_id: sel_sid,
                            playhead_ms: new_ph,
                            drag_finished: false,
                        });
                    }
                }
                TimelineDragMode::TrimIn => {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    let proposed_in = x_to_media(pos.x);
                    let (new_in, new_out) =
                        apply_trim_in_drag(proposed_in, requested_out_ms, min_ms, max_ms);
                    timeline.playhead_ms = new_in;
                    events.push(TimelineUiEvent::SelectionChanged {
                        session_id: sel_sid,
                        game_name: game_name.clone(),
                        in_ms: new_in,
                        out_ms: new_out,
                        drag_finished: false,
                    });
                    events.push(TimelineUiEvent::PlayheadScrubbed {
                        session_id: sel_sid,
                        playhead_ms: new_in,
                        drag_finished: false,
                    });
                }
                TimelineDragMode::TrimOut => {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    let proposed_out = x_to_media(pos.x);
                    let (new_in, new_out) =
                        apply_trim_out_drag(requested_in_ms, proposed_out, min_ms, max_ms);
                    timeline.playhead_ms = new_out;
                    events.push(TimelineUiEvent::SelectionChanged {
                        session_id: sel_sid,
                        game_name: game_name.clone(),
                        in_ms: new_in,
                        out_ms: new_out,
                        drag_finished: false,
                    });
                    events.push(TimelineUiEvent::PlayheadScrubbed {
                        session_id: sel_sid,
                        playhead_ms: new_out,
                        drag_finished: false,
                    });
                }
                TimelineDragMode::TrimRange {
                    grab_visual_ms,
                    orig_in_ms,
                    orig_out_ms,
                } => {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    let cur_vis = x_to_vis(pos.x);
                    let delta_ms = cur_vis as i64 - grab_visual_ms as i64;
                    let (new_in, new_out) =
                        apply_trim_range_shift(delta_ms, orig_in_ms, orig_out_ms, min_ms, max_ms);
                    events.push(TimelineUiEvent::SelectionChanged {
                        session_id: sel_sid,
                        game_name: game_name.clone(),
                        in_ms: new_in,
                        out_ms: new_out,
                        drag_finished: false,
                    });
                }
                TimelineDragMode::None => {}
            }
        }
    }

    if response.drag_stopped() {
        let prev_mode = timeline.drag_mode;
        timeline.drag_mode = TimelineDragMode::None;
        match prev_mode {
            TimelineDragMode::Playhead => {
                events.push(TimelineUiEvent::PlayheadScrubbed {
                    session_id: sel_sid,
                    playhead_ms: timeline.playhead_ms,
                    drag_finished: true,
                });
            }
            TimelineDragMode::TrimIn
            | TimelineDragMode::TrimOut
            | TimelineDragMode::TrimRange { .. } => {
                events.push(TimelineUiEvent::SelectionChanged {
                    session_id: sel_sid,
                    game_name: game_name.clone(),
                    in_ms: requested_in_ms,
                    out_ms: requested_out_ms,
                    drag_finished: true,
                });
            }
            TimelineDragMode::None => {}
        }
    }

    // ==================== PINTURA DA TIMELINE ====================
    let painter = ui.painter_at(rect);

    // Fundo escuro de editor.
    painter.rect_filled(rect, 5.0_f32, egui::Color32::from_rgb(16, 20, 28));
    painter.rect_filled(ruler_rect, 0.0_f32, egui::Color32::from_rgb(22, 27, 38));
    painter.line_segment(
        [
            egui::pos2(rect.left(), ruler_rect.bottom()),
            egui::pos2(rect.right(), ruler_rect.bottom()),
        ],
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(44, 52, 68)),
    );

    // 1) Régua de tempo limpa (`MM:SS` / `HH:MM:SS`) com espaçamento adaptativo sem sobreposição.
    let step_ms = pick_ruler_step_ms(timeline.zoom_ms_per_px, 84.0_f32);
    let first_tick = (timeline.scroll_start_ms / step_ms) * step_ms;
    let vis_end = timeline
        .scroll_start_ms
        .saturating_add(visible_visual_span)
        .min(total_visual_ms);
    let mut tick_vis = first_tick;
    while tick_vis <= vis_end.saturating_add(step_ms) {
        let tx = vis_to_x(tick_vis);
        if tx >= rect.left() - 2.0_f32 && tx <= rect.right() + 2.0_f32 {
            let media_t = visual_map.visual_to_media_ms(tick_vis);
            painter.line_segment(
                [
                    egui::pos2(tx, ruler_rect.bottom() - 7.0_f32),
                    egui::pos2(tx, ruler_rect.bottom()),
                ],
                egui::Stroke::new(1.0_f32, egui::Color32::from_gray(115)),
            );
            painter.text(
                egui::pos2(tx + 3.0_f32, ruler_rect.top() + 3.0_f32),
                egui::Align2::LEFT_TOP,
                format_timeline_clock(media_t, false),
                egui::FontId::monospace(10.5_f32),
                egui::Color32::from_gray(175),
            );
        }
        // Marca menor intermediária.
        let half_tick = tick_vis.saturating_add(step_ms / 2);
        let hx = vis_to_x(half_tick);
        if hx >= rect.left() && hx <= rect.right() {
            painter.line_segment(
                [
                    egui::pos2(hx, ruler_rect.bottom() - 4.0_f32),
                    egui::pos2(hx, ruler_rect.bottom()),
                ],
                egui::Stroke::new(1.0_f32, egui::Color32::from_gray(70)),
            );
        }
        if tick_vis > total_visual_ms {
            break;
        }
        tick_vis = tick_vis.saturating_add(step_ms);
    }

    // 2) Faixa contínua de trechos gravados (fundo sutil com acento da cor do jogo).
    for run in visual_map.runs() {
        let rx0 = vis_to_x(run.visual_start_ms).clamp(rect.left(), rect.right());
        let rx1 = vis_to_x(run.visual_end_ms).clamp(rect.left(), rect.right());
        if rx1 <= rx0 + 0.5_f32 {
            continue;
        }
        let run_rect = egui::Rect::from_min_max(
            egui::pos2(rx0, thumb_band.top()),
            egui::pos2(rx1, thumb_band.bottom()),
        );
        painter.rect_filled(run_rect, 2.0_f32, egui::Color32::from_rgb(24, 30, 42));
        // Filete colorido sutil no rodapé da faixa indicando a cor do jogo.
        let accent_bar = egui::Rect::from_min_max(
            egui::pos2(rx0, thumb_band.bottom() - 3.0_f32),
            egui::pos2(rx1, thumb_band.bottom()),
        );
        painter.rect_filled(accent_bar, 0.0_f32, game_color);
    }

    // 3) Faixa contínua de miniaturas lado a lado preenchendo os trechos gravados
    //    com limite máximo de distância temporal para nunca repetir um quadro antigo em toda a barra.
    let tile_h = (thumb_band.height() - 4.0_f32).max(28.0_f32);
    let tile_w = (tile_h * (16.0_f32 / 9.0_f32)).clamp(56.0_f32, 118.0_f32);
    let max_thumb_dist_ms = ((tile_w as f64 * timeline.zoom_ms_per_px) as u64).max(12_000);
    if !timeline.thumbnails.is_empty() {
        for run in visual_map.runs() {
            let rx0 = vis_to_x(run.visual_start_ms).clamp(rect.left(), rect.right());
            let rx1 = vis_to_x(run.visual_end_ms).clamp(rect.left(), rect.right());
            if rx1 <= rx0 + 4.0_f32 {
                continue;
            }
            let mut cursor_x = rx0;
            while cursor_x < rx1 {
                let next_x = (cursor_x + tile_w).min(rx1);
                let cell_w = next_x - cursor_x;
                if cell_w < 3.0_f32 {
                    break;
                }
                let mid_media = x_to_media(cursor_x + cell_w * 0.5_f32);
                let cell_rect = egui::Rect::from_min_max(
                    egui::pos2(cursor_x, thumb_band.top()),
                    egui::pos2(next_x, thumb_band.bottom() - 3.0_f32),
                );
                if let Some(nearest) = crate::ui::preview::find_nearest_thumbnail_within(
                    &timeline.thumbnails,
                    mid_media,
                    max_thumb_dist_ms,
                ) {
                    if let Some(tex) = preview_mgr.get_texture(nearest.descriptor.thumbnail_id) {
                        let u_max = (cell_w / tile_w).clamp(0.05_f32, 1.0_f32);
                        painter.image(
                            tex.texture.id(),
                            cell_rect,
                            egui::Rect::from_min_max(
                                egui::pos2(0.0_f32, 0.0_f32),
                                egui::pos2(u_max, 1.0_f32),
                            ),
                            egui::Color32::WHITE,
                        );
                    }
                }
                cursor_x = next_x;
            }
        }
    }

    // 4) Marcadores compactos e discretos para pausas reais entre trechos (sem bloco amarelo gigante!).
    let mut hovered_gap: Option<VisualGapMarker> = None;
    for gap in visual_map.gaps() {
        let raw_x0 = vis_to_x(gap.visual_start_ms);
        let raw_x1 = vis_to_x(gap.visual_end_ms);
        if raw_x1 < rect.left() || raw_x0 > rect.right() {
            continue;
        }
        let center_x = (raw_x0 + raw_x1) * 0.5_f32;
        let half_w = ((raw_x1 - raw_x0) * 0.5_f32).clamp(3.0_f32, 9.0_f32);
        let marker_rect = egui::Rect::from_min_max(
            egui::pos2((center_x - half_w).max(rect.left()), thumb_band.top()),
            egui::pos2((center_x + half_w).min(rect.right()), thumb_band.bottom()),
        );
        painter.rect_filled(
            marker_rect,
            2.0_f32,
            egui::Color32::from_rgba_unmultiplied(28, 24, 16, 235),
        );
        painter.rect_stroke(
            marker_rect,
            2.0_f32,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(225, 175, 55)),
            egui::StrokeKind::Inside,
        );
        // Pequeno ícone de pausa (`||`) no centro do marcador estreito.
        let cy = marker_rect.center().y;
        painter.line_segment(
            [
                egui::pos2(center_x - 1.5_f32, cy - 6.0_f32),
                egui::pos2(center_x - 1.5_f32, cy + 6.0_f32),
            ],
            egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(240, 195, 75)),
        );
        painter.line_segment(
            [
                egui::pos2(center_x + 1.5_f32, cy - 6.0_f32),
                egui::pos2(center_x + 1.5_f32, cy + 6.0_f32),
            ],
            egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(240, 195, 75)),
        );

        if let Some(pos) = response.hover_pos() {
            if marker_rect.expand(4.0_f32).contains(pos) {
                hovered_gap = Some(*gap);
            }
        }
    }

    // 5) Máscara escurecida fora do corte + destaque de seleção + pré-roll IDR + alças grossas In/Out.
    if has_trim {
        let sx0 = trim_in_x.clamp(rect.left(), rect.right());
        let sx1 = trim_out_x.clamp(rect.left(), rect.right());

        // Escurece área fora do corte para destacar imediatamente o clipe selecionado.
        if sx0 > rect.left() {
            let left_dim = egui::Rect::from_min_max(
                egui::pos2(rect.left(), thumb_band.top()),
                egui::pos2(sx0, thumb_band.bottom()),
            );
            painter.rect_filled(
                left_dim,
                0.0_f32,
                egui::Color32::from_rgba_unmultiplied(8, 10, 16, 155),
            );
        }
        if sx1 < rect.right() {
            let right_dim = egui::Rect::from_min_max(
                egui::pos2(sx1, thumb_band.top()),
                egui::pos2(rect.right(), thumb_band.bottom()),
            );
            painter.rect_filled(
                right_dim,
                0.0_f32,
                egui::Color32::from_rgba_unmultiplied(8, 10, 16, 155),
            );
        }

        // Indicação sutil do pré-roll IDR automático (quando `snapped_in_ms < requested_in_ms`).
        if let Some(ain) = snapped_in_ms {
            if ain < requested_in_ms {
                let ix0 = media_to_x(ain).clamp(rect.left(), rect.right());
                if sx0 > ix0 + 1.0_f32 {
                    let pre_rect = egui::Rect::from_min_max(
                        egui::pos2(ix0, thumb_band.top()),
                        egui::pos2(sx0, thumb_band.bottom()),
                    );
                    painter.rect_filled(
                        pre_rect,
                        0.0_f32,
                        egui::Color32::from_rgba_unmultiplied(80, 210, 140, 48),
                    );
                }
            }
        }

        // Barra superior arrastável do intervalo selecionado (para deslocar o corte mantendo a duração).
        let sel_accent = egui::Color32::from_rgb(66, 165, 245);
        if sx1 > sx0 + 2.0_f32 {
            let top_bar = egui::Rect::from_min_max(
                egui::pos2(sx0, trim_bar_rect.top() + 1.0_f32),
                egui::pos2(sx1, trim_bar_rect.bottom()),
            );
            painter.rect_filled(top_bar, 2.0_f32, egui::Color32::from_rgb(40, 120, 200));
            if top_bar.width() >= 70.0_f32 {
                let dur_lbl =
                    format_duration_compact(requested_out_ms.saturating_sub(requested_in_ms));
                painter.text(
                    top_bar.center(),
                    egui::Align2::CENTER_CENTER,
                    dur_lbl,
                    egui::FontId::proportional(10.5_f32),
                    egui::Color32::WHITE,
                );
            }

            let sel_box = egui::Rect::from_min_max(
                egui::pos2(sx0, trim_bar_rect.top() + 1.0_f32),
                egui::pos2(sx1, thumb_band.bottom()),
            );
            painter.rect_stroke(
                sel_box,
                2.0_f32,
                egui::Stroke::new(2.0_f32, sel_accent),
                egui::StrokeKind::Inside,
            );
        }

        // Alça grossa esquerda (In).
        if trim_in_x >= rect.left() - 8.0_f32 && trim_in_x <= rect.right() + 8.0_f32 {
            draw_trim_handle(
                &painter,
                trim_in_x.clamp(rect.left(), rect.right()),
                trim_bar_rect.top() + 1.0_f32,
                thumb_band.bottom(),
                true,
                matches!(timeline.drag_mode, TimelineDragMode::TrimIn),
            );
        }
        // Alça grossa direita (Out).
        if trim_out_x >= rect.left() - 8.0_f32 && trim_out_x <= rect.right() + 8.0_f32 {
            draw_trim_handle(
                &painter,
                trim_out_x.clamp(rect.left(), rect.right()),
                trim_bar_rect.top() + 1.0_f32,
                thumb_band.bottom(),
                false,
                matches!(timeline.drag_mode, TimelineDragMode::TrimOut),
            );
        }
    }

    // 6) Playhead branco arrastável com marcador triangular no topo da régua.
    if playhead_x >= rect.left() - 1.0_f32 && playhead_x <= rect.right() + 1.0_f32 {
        let px = playhead_x.clamp(rect.left(), rect.right());
        painter.line_segment(
            [
                egui::pos2(px, ruler_rect.top() + 10.0_f32),
                egui::pos2(px, rect.bottom()),
            ],
            egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
        );
        let cap = vec![
            egui::pos2(px - 6.5_f32, ruler_rect.top() + 1.0_f32),
            egui::pos2(px + 6.5_f32, ruler_rect.top() + 1.0_f32),
            egui::pos2(px, ruler_rect.top() + 12.0_f32),
        ];
        painter.add(egui::Shape::convex_polygon(
            cap,
            egui::Color32::WHITE,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(20, 26, 36)),
        ));
    }

    // Borda externa da faixa.
    painter.rect_stroke(
        rect,
        5.0_f32,
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(48, 56, 72)),
        egui::StrokeKind::Inside,
    );

    // Tooltip de arraste de alça In/Out (mostra timestamp + duração exata em tempo real).
    if has_trim
        && matches!(
            timeline.drag_mode,
            TimelineDragMode::TrimIn | TimelineDragMode::TrimOut
        )
    {
        let (anchor_x, edge_lbl, edge_ms) = match timeline.drag_mode {
            TimelineDragMode::TrimIn => (trim_in_x, "In", requested_in_ms),
            _ => (trim_out_x, "Out", requested_out_ms),
        };
        let dur_text = format_duration_compact(requested_out_ms.saturating_sub(requested_in_ms));
        let label = format!(
            "{edge_lbl} {} · {dur_text}",
            format_timeline_clock(edge_ms, true)
        );
        let galley = painter.layout_no_wrap(
            label,
            egui::FontId::monospace(10.5_f32),
            egui::Color32::WHITE,
        );
        let pill_w = galley.size().x + 12.0_f32;
        let hint_x = anchor_x.clamp(
            rect.left() + pill_w * 0.5_f32 + 2.0_f32,
            rect.right() - pill_w * 0.5_f32 - 2.0_f32,
        );
        let pill = egui::Rect::from_center_size(
            egui::pos2(hint_x, ruler_rect.center().y),
            egui::vec2(pill_w, galley.size().y + 4.0_f32),
        );
        painter.rect_filled(pill, 3.0_f32, egui::Color32::from_rgb(32, 108, 185));
        painter.galley(
            egui::pos2(
                pill.left() + 6.0_f32,
                pill.center().y - galley.size().y * 0.5_f32,
            ),
            galley,
            egui::Color32::WHITE,
        );
    } else if let Some(gap) = hovered_gap {
        response.on_hover_text(format!(
            "Pausa / sem gravação ({})",
            format_duration_compact(gap.real_gap_ms)
        ));
    } else if response.hovered() && !timeline.is_dragging() {
        if let Some(pos) = response.hover_pos() {
            let hover_media_ms = x_to_media(pos.x);
            let hint_x = pos.x.clamp(rect.left() + 26.0_f32, rect.right() - 26.0_f32);
            let label = format_timeline_clock(hover_media_ms, true);
            let galley = painter.layout_no_wrap(
                label,
                egui::FontId::monospace(10.5_f32),
                egui::Color32::from_gray(240),
            );
            let pill = egui::Rect::from_center_size(
                egui::pos2(hint_x, ruler_rect.center().y),
                galley.size() + egui::vec2(10.0_f32, 4.0_f32),
            );
            painter.rect_filled(
                pill,
                3.0_f32,
                egui::Color32::from_rgba_unmultiplied(15, 20, 30, 230),
            );
            painter.galley(
                egui::pos2(
                    pill.left() + 5.0_f32,
                    pill.center().y - galley.size().y * 0.5_f32,
                ),
                galley,
                egui::Color32::WHITE,
            );
        }
    }

    // 7) Barra horizontal de pan logo abaixo da timeline (arrastar polegar ou clicar na trilha).
    ui.add_space(3.0_f32);
    let pan_h = 14.0_f32;
    let (pan_rect, pan_resp) =
        ui.allocate_exact_size(egui::vec2(avail_w, pan_h), egui::Sense::click_and_drag());
    let can_pan = max_scroll_visual > 0;
    let thumb_frac =
        (visible_visual_span as f64 / total_visual_ms as f64).clamp(0.06, 1.0) as f32;
    let thumb_w = (pan_rect.width() * thumb_frac).clamp(36.0_f32, pan_rect.width());
    let track_movable = (pan_rect.width() - thumb_w).max(0.0_f32);
    let scroll_frac = if can_pan {
        (timeline.scroll_start_ms as f64 / max_scroll_visual as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0_f32
    };
    let thumb_left = pan_rect.left() + track_movable * scroll_frac;
    let thumb_rect = egui::Rect::from_min_max(
        egui::pos2(thumb_left, pan_rect.top() + 2.0_f32),
        egui::pos2(thumb_left + thumb_w, pan_rect.bottom() - 2.0_f32),
    );

    if can_pan && pan_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
    }

    if can_pan && track_movable > 0.5_f32 {
        if pan_resp.drag_started() {
            if let Some(pos) = pan_resp.interact_pointer_pos() {
                timeline.is_pan_dragging = true;
                timeline.mark_user_interacted(sel_sid);
                timeline.last_viewport_change_at = Some(Instant::now());
                if thumb_rect.contains(pos) {
                    timeline.pan_drag_grab_offset_px = Some(pos.x - thumb_rect.left());
                } else {
                    timeline.pan_drag_grab_offset_px = Some(thumb_w * 0.5_f32);
                    let new_left = (pos.x - thumb_w * 0.5_f32 - pan_rect.left())
                        .clamp(0.0_f32, track_movable);
                    timeline.scroll_start_ms =
                        ((new_left as f64 / track_movable as f64) * max_scroll_visual as f64)
                            .round() as u64;
                }
            }
        } else if pan_resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            timeline.is_pan_dragging = true;
            if let Some(pos) = pan_resp.interact_pointer_pos() {
                let offset = timeline.pan_drag_grab_offset_px.unwrap_or(thumb_w * 0.5_f32);
                let new_left = (pos.x - offset - pan_rect.left()).clamp(0.0_f32, track_movable);
                timeline.scroll_start_ms =
                    ((new_left as f64 / track_movable as f64) * max_scroll_visual as f64).round()
                        as u64;
                timeline.mark_user_interacted(sel_sid);
                timeline.last_viewport_change_at = Some(Instant::now());
            }
        } else if pan_resp.clicked() {
            if let Some(pos) = pan_resp.interact_pointer_pos() {
                let new_left = (pos.x - thumb_w * 0.5_f32 - pan_rect.left())
                    .clamp(0.0_f32, track_movable);
                timeline.scroll_start_ms =
                    ((new_left as f64 / track_movable as f64) * max_scroll_visual as f64).round()
                        as u64;
                timeline.mark_user_interacted(sel_sid);
                timeline.last_viewport_change_at = Some(Instant::now());
            }
        }
        if pan_resp.drag_stopped() || !pan_resp.dragged() {
            timeline.is_pan_dragging = false;
            timeline.pan_drag_grab_offset_px = None;
        }
    } else {
        timeline.is_pan_dragging = false;
        timeline.pan_drag_grab_offset_px = None;
    }

    // Recompute thumb position after interaction so paint has zero lag.
    let updated_frac = if can_pan {
        (timeline.scroll_start_ms as f64 / max_scroll_visual as f64).clamp(0.0, 1.0) as f32
    } else {
        0.0_f32
    };
    let draw_thumb_left = pan_rect.left() + track_movable * updated_frac;
    let draw_thumb_rect = egui::Rect::from_min_max(
        egui::pos2(draw_thumb_left, pan_rect.top() + 2.0_f32),
        egui::pos2(draw_thumb_left + thumb_w, pan_rect.bottom() - 2.0_f32),
    );
    let pan_painter = ui.painter_at(pan_rect);
    pan_painter.rect_filled(pan_rect, 4.0_f32, egui::Color32::from_rgb(18, 22, 32));
    pan_painter.rect_stroke(
        pan_rect,
        4.0_f32,
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(40, 48, 64)),
        egui::StrokeKind::Inside,
    );
    let thumb_fill = if !can_pan {
        egui::Color32::from_rgb(42, 50, 66)
    } else if timeline.is_pan_dragging {
        egui::Color32::from_rgb(92, 175, 245)
    } else if pan_resp.hovered() {
        egui::Color32::from_rgb(76, 132, 192)
    } else {
        egui::Color32::from_rgb(58, 92, 136)
    };
    pan_painter.rect_filled(draw_thumb_rect, 3.0_f32, thumb_fill);
    if can_pan && draw_thumb_rect.width() >= 28.0_f32 {
        let cx = draw_thumb_rect.center().x;
        let cy = draw_thumb_rect.center().y;
        for dx in [-4.0_f32, 0.0_f32, 4.0_f32] {
            pan_painter.line_segment(
                [
                    egui::pos2(cx + dx, cy - 3.0_f32),
                    egui::pos2(cx + dx, cy + 3.0_f32),
                ],
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(235, 245, 255, 160)),
            );
        }
    }

    events
}

fn draw_trim_handle(
    painter: &egui::Painter,
    x: f32,
    top: f32,
    bottom: f32,
    _is_left: bool,
    active: bool,
) {
    let w = 10.0_f32;
    let rect = egui::Rect::from_min_max(
        egui::pos2(x - w * 0.5_f32, top),
        egui::pos2(x + w * 0.5_f32, bottom),
    );
    let fill = if active {
        egui::Color32::from_rgb(100, 195, 255)
    } else {
        egui::Color32::from_rgb(66, 165, 245)
    };
    painter.rect_filled(rect, 3.0_f32, fill);
    painter.rect_stroke(
        rect,
        3.0_f32,
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(18, 30, 48)),
        egui::StrokeKind::Inside,
    );
    // Duas ranhuras verticais de grip para sinalizar visualmente que a alça é arrastável.
    let cy = rect.center().y;
    let grip_col = egui::Color32::from_rgb(14, 24, 38);
    for dx in [-1.5_f32, 1.5_f32] {
        painter.line_segment(
            [
                egui::pos2(rect.center().x + dx, cy - 10.0_f32),
                egui::pos2(rect.center().x + dx, cy + 10.0_f32),
            ],
            egui::Stroke::new(1.2_f32, grip_col),
        );
    }
}

fn pick_ruler_step_ms(zoom_ms_per_px: f64, min_px_per_tick: f32) -> u64 {
    let target_ms = (zoom_ms_per_px * f64::from(min_px_per_tick)).max(1_000.0);
    const CANDIDATES: &[u64] = &[
        1_000,
        2_000,
        5_000,
        10_000,
        15_000,
        30_000,
        60_000,
        120_000,
        300_000,
        600_000,
        900_000,
        1_800_000,
        3_600_000,
    ];
    for &step in CANDIDATES {
        if step as f64 >= target_ms {
            return step;
        }
    }
    3_600_000
}
