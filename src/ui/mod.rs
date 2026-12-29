pub mod export;
pub mod preview;
pub mod settings;
pub mod timeline;

pub use export::{
    format_ms_short, render_export_controls, render_exports_history_panel, ActiveExportPlan,
    ExportIpcDispatcher, ExportSplitAction, ExportUiAction, RouterExportDispatcher,
    SelectionExportController, SplitButtonOutcome,
};
pub use preview::{
    find_nearest_thumbnail, AsyncThumbnailDecoder, CachedGpuTexture, DecodedThumbnailRgba,
    NearestThumbnailMatch, PreviewTextureManager, ThumbnailCacheStats, ThumbnailLruCache,
    DEFAULT_DECODE_QUEUE_CAPACITY, DEFAULT_THUMBNAIL_LRU_CAPACITY,
};
pub use settings::{render_settings_panel, SettingsDraft, SettingsUiAction};
pub use timeline::{
    analyze_selection_pauses, color32_from_rgb, render_timeline_panel, PauseCrossingAnalysis,
    TimelineState, TimelineUiEvent, DEFAULT_TIMELINE_PAGE_LIMIT, DEFAULT_ZOOM_MS_PER_PX,
    MAX_ZOOM_MS_PER_PX, MIN_ZOOM_MS_PER_PX,
};

use crate::ipc::pipe::{NamedPipeClient, PipeError};
use crate::ipc::protocol::{DaemonStatusSnapshot, IpcCommand, IpcResponsePayload};
use crate::store::index::{ExportMode, ExportOutcomeRecord};
use eframe::egui;
use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
use eframe::wgpu::{Backends, InstanceDescriptor, PowerPreference};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct UiLaunchConfig {
    pub pipe_name: String,
    pub auth_token: String,
    pub daemon_pid: u32,
    pub default_save_last_seconds: u32,
}

/// Constrói a configuração `wgpu` travada do processo `--ui` conforme especificação (seção 5.1 / B4):
/// estritamente `Backends::DX12` e `PowerPreference::LowPower`.
pub fn build_ui_wgpu_configuration() -> WgpuConfiguration {
    WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(WgpuSetupCreateNew {
            instance_descriptor: InstanceDescriptor {
                backends: Backends::DX12,
                ..Default::default()
            },
            power_preference: PowerPreference::LowPower,
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Opções nativas do `eframe` para o processo gráfico `--ui`.
pub fn build_ui_native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: build_ui_wgpu_configuration(),
        viewport: egui::ViewportBuilder::default()
            .with_title("Izanagi")
            .with_inner_size([1180.0, 740.0])
            .with_min_inner_size([860.0, 540.0]),
        ..Default::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCloseDisposition {
    /// Mantém a janela aberta (nenhum fechamento solicitado).
    KeepOpen,
    /// Primeira interseção de `WM_CLOSE` / "Enviar à bandeja": cancelar fechamento imediato,
    /// drenar `ReleasePlan` no IPC e em seguida encerrar somente `--ui`.
    CancelCloseAndDrainPlans { released_plans: usize },
    /// Planos já drenados: encerrar exclusivamente o processo `--ui` (sem parar `--daemon`).
    CloseUiProcessOnly,
}

/// Máquina de estados determinística do ciclo de vida da janela `--ui` (seção 5.1 / B4):
/// - `WM_SIZE` / `SIZE_MINIMIZED` (`Win+D`, `Alt+Tab`, minimizar): mantém o processo `--ui` vivo e
///   suspende repaints/polling.
/// - `WM_CLOSE` / "Enviar à bandeja": intercepta fechamento, drena `ReleasePlan` via IPC (executando
///   `DELETE` em planos `planning` não confirmados no SQLite) e encerra **somente** `--ui` sem parar `--daemon`.
#[derive(Debug, Clone, Default)]
pub struct UiLifecycleState {
    minimized: bool,
    repaints_suspended: bool,
    close_intercepted: bool,
    plans_released: bool,
    allow_ui_process_exit: bool,
    active_plan_ids: Vec<i64>,
}

impl UiLifecycleState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_minimized(&self) -> bool {
        self.minimized
    }

    pub fn are_repaints_suspended(&self) -> bool {
        self.repaints_suspended
    }

    pub fn is_ui_exit_allowed(&self) -> bool {
        self.allow_ui_process_exit
    }

    pub fn has_released_plans(&self) -> bool {
        self.plans_released
    }

    pub fn track_plan(&mut self, export_id: i64) {
        if !self.active_plan_ids.contains(&export_id) {
            self.active_plan_ids.push(export_id);
        }
    }

    pub fn untrack_plan(&mut self, export_id: i64) {
        self.active_plan_ids.retain(|&id| id != export_id);
    }

    pub fn tracked_plan_ids(&self) -> &[i64] {
        &self.active_plan_ids
    }

    /// Trata `WM_SIZE` / `SIZE_MINIMIZED` (`Win+D`, `Alt+Tab`, minimizar):
    /// nunca fecha `--ui`, apenas suspende repaints enquanto minimizada.
    pub fn on_minimized_changed(&mut self, is_minimized: bool) {
        self.minimized = is_minimized;
        self.repaints_suspended = is_minimized;
    }

    /// Trata `WM_CLOSE` ou clique em "Enviar à bandeja".
    /// Drena todos os planos `planning` não confirmados antes de permitir o encerramento de `--ui`.
    pub fn on_close_or_send_to_tray<F>(&mut self, drain_plans: F) -> UiCloseDisposition
    where
        F: FnOnce(&[i64]) -> usize,
    {
        if self.allow_ui_process_exit {
            return UiCloseDisposition::CloseUiProcessOnly;
        }

        self.close_intercepted = true;
        let released = drain_plans(&self.active_plan_ids);
        self.active_plan_ids.clear();
        self.plans_released = true;
        self.allow_ui_process_exit = true;

        UiCloseDisposition::CancelCloseAndDrainPlans {
            released_plans: released,
        }
    }

    /// Passo seguinte após `CancelCloseAndDrainPlans`, confirmando encerramento exclusivo de `--ui`.
    pub fn complete_ui_only_close(&self) -> UiCloseDisposition {
        if self.allow_ui_process_exit {
            UiCloseDisposition::CloseUiProcessOnly
        } else {
            UiCloseDisposition::KeepOpen
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiTab {
    Timeline,
    Exports,
    Settings,
}

struct PipeDispatcher<'a> {
    config: &'a UiLaunchConfig,
    client: &'a mut Option<NamedPipeClient>,
}

impl PipeDispatcher<'_> {
    fn ensure_connected(&mut self) -> Result<(), PipeError> {
        if self.client.is_some() {
            return Ok(());
        }
        let connected = NamedPipeClient::connect_expected(
            &self.config.pipe_name,
            &self.config.auth_token,
            Duration::from_secs(2),
            self.config.daemon_pid,
        )?;
        *self.client = Some(connected);
        Ok(())
    }
}

impl ExportIpcDispatcher for PipeDispatcher<'_> {
    fn dispatch(&mut self, command: IpcCommand) -> Result<IpcResponsePayload, String> {
        self.ensure_connected().map_err(|e| e.to_string())?;
        let Some(client) = self.client.as_mut() else {
            return Err(PipeError::Disconnected.to_string());
        };
        match client.send_command(command) {
            Ok(resp) => Ok(resp.payload),
            Err(err) => {
                *self.client = None;
                Err(err.to_string())
            }
        }
    }
}

struct IzanagiUiApp {
    config: UiLaunchConfig,
    client: Option<NamedPipeClient>,
    last_poll: std::time::Instant,
    status: Option<DaemonStatusSnapshot>,
    lifecycle: UiLifecycleState,
    active_tab: UiTab,
    timeline: TimelineState,
    preview_mgr: PreviewTextureManager,
    export_ctrl: SelectionExportController,
    exports_history: Vec<ExportOutcomeRecord>,
    settings: SettingsDraft,
    save_last_seconds: u32,
    export_seq_counter: u64,
    feedback: String,
    pending_close_command: bool,
}

fn current_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

impl IzanagiUiApp {
    fn new(config: UiLaunchConfig) -> Self {
        let save_last_seconds = config.default_save_last_seconds.max(1);
        let now_ms = current_utc_ms();
        let mut app = Self {
            config,
            client: None,
            last_poll: std::time::Instant::now(),
            status: None,
            lifecycle: UiLifecycleState::new(),
            active_tab: UiTab::Timeline,
            timeline: TimelineState::new(now_ms),
            preview_mgr: PreviewTextureManager::new(DEFAULT_THUMBNAIL_LRU_CAPACITY),
            export_ctrl: SelectionExportController::new(),
            exports_history: Vec::new(),
            settings: SettingsDraft::default(),
            save_last_seconds,
            export_seq_counter: 1,
            feedback: "Conectando ao daemon local...".to_string(),
            pending_close_command: false,
        };
        app.refresh_all();
        app
    }

    fn send_command(&mut self, command: IpcCommand) -> Result<IpcResponsePayload, String> {
        let mut disp = PipeDispatcher {
            config: &self.config,
            client: &mut self.client,
        };
        disp.dispatch(command)
    }

    fn refresh_all(&mut self) {
        self.refresh_status();
        self.refresh_config();
        self.reload_timeline_window();
        self.refresh_exports_list();
    }

    fn refresh_status(&mut self) {
        match self.send_command(IpcCommand::GetStatus) {
            Ok(IpcResponsePayload::Status(snapshot)) => {
                self.status = Some(snapshot);
                if self.feedback.is_empty() {
                    self.feedback = "Conectado ao daemon local via Named Pipe.".to_string();
                }
            }
            Ok(IpcResponsePayload::Error(err)) => {
                self.feedback = format!("Erro do daemon: {err}");
            }
            Ok(_) => {}
            Err(err) => {
                self.feedback = format!("Daemon indisponível: {err}");
            }
        }
    }

    fn refresh_config(&mut self) {
        if let Ok(IpcResponsePayload::Config {
            config,
            shortcuts,
            games,
            managed_bytes,
            free_volume_bytes,
        }) = self.send_command(IpcCommand::GetConfig)
        {
            self.settings = SettingsDraft::from_config(
                config,
                shortcuts,
                games,
                managed_bytes,
                free_volume_bytes,
            );
        }
    }

    fn reload_timeline_window(&mut self) {
        let now_ms = current_utc_ms();
        if self.timeline.window_end_utc_ms < now_ms {
            self.timeline.window_end_utc_ms = now_ms.saturating_add(60_000);
        }
        self.timeline.clear_entries();
        self.load_timeline_page(None);
        self.sync_default_selection_for_active_session();
        self.refresh_visible_thumbnails_descriptors();
    }

    fn load_timeline_page(&mut self, cursor: Option<crate::store::index::TimelineCursor>) {
        match self.send_command(IpcCommand::QueryTimeline {
            from_utc_ms: self.timeline.window_start_utc_ms,
            to_utc_ms: self.timeline.window_end_utc_ms,
            cursor,
            limit: self.timeline.page_limit,
        }) {
            Ok(IpcResponsePayload::TimelinePage {
                items,
                next_cursor,
                has_more,
            }) => {
                self.timeline.append_page(items, next_cursor, has_more);
            }
            Ok(IpcResponsePayload::Error(err)) => {
                self.feedback = format!("Erro ao paginar timeline: {err}");
            }
            _ => {}
        }
    }

    fn sync_default_selection_for_active_session(&mut self) {
        let Some(sid) = self.timeline.selected_session_id else {
            return;
        };
        if self.export_ctrl.session_id == Some(sid) && self.export_ctrl.has_valid_selection() {
            return;
        }
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            return;
        };
        let game_name = self
            .timeline
            .session_entries(sid)
            .first()
            .map(|e| e.game_display_name.clone())
            .unwrap_or_else(|| format!("Sessão #{sid}"));
        let default_out = max_ms
            .min(min_ms.saturating_add(30_000))
            .max(min_ms.saturating_add(1));
        let mut disp = PipeDispatcher {
            config: &self.config,
            client: &mut self.client,
        };
        let _ = self.export_ctrl.update_selection(
            &mut disp,
            &mut self.lifecycle,
            sid,
            game_name,
            min_ms,
            default_out,
        );
    }

    fn refresh_visible_thumbnails_descriptors(&mut self) {
        let Some(sid) = self.timeline.selected_session_id else {
            self.timeline.thumbnails.clear();
            return;
        };
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            self.timeline.thumbnails.clear();
            return;
        };
        if let Ok(IpcResponsePayload::ThumbnailsPage { items, .. }) =
            self.send_command(IpcCommand::ListThumbnails {
                session_id: sid,
                from_ms: min_ms,
                to_ms: max_ms.saturating_add(1),
                cursor: None,
                limit: 128,
            })
        {
            self.timeline.thumbnails = items;
        }
    }

    fn prefetch_visible_thumbnails(&mut self, viewport_width_px: f32) {
        if self.lifecycle.are_repaints_suspended() {
            return;
        }
        let (vis_from, vis_to) = self.timeline.visible_range_ms(viewport_width_px);
        let margin = vis_to.saturating_sub(vis_from) / 4;
        let active_from = vis_from.saturating_sub(margin);
        let active_to = vis_to.saturating_add(margin);

        let visible: Vec<_> = self
            .timeline
            .thumbnails
            .iter()
            .filter(|d| d.timestamp_ms >= active_from && d.timestamp_ms <= active_to)
            .cloned()
            .collect();

        let missing = self.preview_mgr.sync_viewport_and_collect_missing(
            &visible,
            self.lifecycle.are_repaints_suspended(),
            16,
        );
        if missing.is_empty() {
            return;
        }
        if let Ok(IpcResponsePayload::PreviewBatch { items, .. }) =
            self.send_command(IpcCommand::PreviewBatch {
                thumbnail_ids: missing,
            })
        {
            self.preview_mgr.ingest_preview_batch(&items);
        }
    }

    fn refresh_exports_list(&mut self) {
        if let Ok(IpcResponsePayload::ExportsList { items }) =
            self.send_command(IpcCommand::ListExports { limit: 50 })
        {
            self.exports_history = items;
        }
    }

    fn build_output_path(&mut self, mode: ExportMode) -> String {
        let base_dir: PathBuf = self.settings.config.export_root.clone();
        let game_slug: String = self
            .export_ctrl
            .game_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(32)
            .collect();
        let slug = if game_slug.is_empty() {
            "clip".to_string()
        } else {
            game_slug
        };
        let seq = self.export_seq_counter;
        self.export_seq_counter = self.export_seq_counter.saturating_add(1);
        let ts = current_utc_ms();
        let filename = format!("{slug}_{}_{ts}_{seq}.mp4", mode.as_str());
        base_dir.join(filename).to_string_lossy().to_string()
    }

    fn trigger_send_to_tray_close(&mut self, ctx: &egui::Context) {
        self.preview_mgr.clear_all();
        let mut disp = PipeDispatcher {
            config: &self.config,
            client: &mut self.client,
        };
        let disposition = self
            .export_ctrl
            .on_window_closing(&mut disp, &mut self.lifecycle);
        match disposition {
            UiCloseDisposition::CancelCloseAndDrainPlans { .. } => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.pending_close_command = true;
                ctx.request_repaint();
            }
            UiCloseDisposition::CloseUiProcessOnly => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            UiCloseDisposition::KeepOpen => {}
        }
    }
}

impl eframe::App for IzanagiUiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        self.lifecycle.on_minimized_changed(minimized);

        if self.pending_close_command && self.lifecycle.is_ui_exit_allowed() {
            self.pending_close_command = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            self.trigger_send_to_tray_close(ctx);
            return;
        }

        // Enquanto minimizada (WM_SIZE / SIZE_MINIMIZED), mantém `--ui` vivo sem repaints, prefetch ou uploads GPU.
        if self.lifecycle.are_repaints_suspended() {
            return;
        }

        if self.last_poll.elapsed() >= Duration::from_millis(500) {
            self.last_poll = std::time::Instant::now();
            self.refresh_status();
            self.refresh_exports_list();
        }

        // Sobe até 8 miniaturas já decodificadas fora da thread da UI para texturas GPU (LRU <= 128).
        let uploaded = self.preview_mgr.pump_decoded_into_egui(
            ctx,
            8,
            self.lifecycle.are_repaints_suspended(),
        );
        if uploaded > 0 {
            ctx.request_repaint();
        }

        // Barra superior: navegação, status rápido e "Enviar à bandeja".
        egui::TopBottomPanel::top("izanagi_top_bar").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.heading("Izanagi");
                ui.separator();
                ui.selectable_value(&mut self.active_tab, UiTab::Timeline, "Timeline & Clipes");
                ui.selectable_value(
                    &mut self.active_tab,
                    UiTab::Exports,
                    format!("Exportações ({})", self.exports_history.len()),
                );
                ui.selectable_value(&mut self.active_tab, UiTab::Settings, "Configurações");
                ui.separator();

                let toggle_text = if self.status.as_ref().is_some_and(|s| s.recording_active) {
                    "Pausar captura"
                } else {
                    "Armar captura"
                };
                if ui.button(toggle_text).clicked() {
                    if let Ok(IpcResponsePayload::RecordingToggled { recording_active }) =
                        self.send_command(IpcCommand::ToggleRecording)
                    {
                        self.feedback = if recording_active {
                            "Captura armada no daemon.".to_string()
                        } else {
                            "Captura pausada no daemon.".to_string()
                        };
                        self.refresh_status();
                    }
                }
                if ui
                    .button(format!("Salvar últimos {} s", self.save_last_seconds))
                    .clicked()
                {
                    match self.send_command(IpcCommand::SaveLast {
                        seconds: self.save_last_seconds,
                        upload: false,
                    }) {
                        Ok(IpcResponsePayload::SaveLastAccepted { seconds, .. }) => {
                            self.feedback = format!("Clipe dos últimos {seconds} s solicitado.");
                            self.refresh_status();
                            self.refresh_exports_list();
                        }
                        Ok(IpcResponsePayload::Error(err)) => {
                            self.feedback = format!("Erro SaveLast: {err}");
                        }
                        _ => {}
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("Enviar à bandeja")
                        .on_hover_text(
                            "Fecha somente a interface (--ui) para liberar memória e dispositivo wgpu DX12; o daemon continua gravando na bandeja.",
                        )
                        .clicked()
                    {
                        self.trigger_send_to_tray_close(ctx);
                    }
                    if ui.button("Atualizar").clicked() {
                        self.refresh_all();
                    }
                });
            });
        });

        // Painel central com status do daemon + aba selecionada.
        egui::CentralPanel::default().show(ctx, |ui| {
            // Faixa de status e alertas do daemon (incluindo alertas Windows 10).
            ui.group(|ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.small("GPU UI: wgpu DX12 (LowPower)");
                    ui.separator();
                    if let Some(status) = &self.status {
                        ui.small(format!("Daemon PID {}", status.daemon_pid));
                        ui.separator();
                        let state_lbl = match status.active_session_state.as_deref() {
                            Some("recording") => "Gravando",
                            Some("candidate") => "Confirmando janela",
                            Some("paused") => "Gravação pausada",
                            Some("fault") => "Falha de captura",
                            _ if status.recording_active => "Aguardando jogo",
                            _ => "Captura desligada",
                        };
                        ui.colored_label(
                            if status.recording_active {
                                egui::Color32::from_rgb(90, 215, 130)
                            } else {
                                egui::Color32::from_gray(180)
                            },
                            state_lbl,
                        );
                        if let Some(game) = &status.active_game_name {
                            ui.separator();
                            ui.small(format!("Jogo: {game}"));
                        }
                        ui.separator();
                        ui.small(format!("Planos planning: {}", status.active_plan_count));
                    } else {
                        ui.colored_label(egui::Color32::from_rgb(230, 120, 90), &self.feedback);
                    }
                });

                if let Some(status) = &self.status {
                    if status.wgc_yellow_border_mandatory {
                        ui.colored_label(
                            egui::Color32::from_rgb(235, 190, 55),
                            "⚠ Windows 10: a borda amarela do WGC é obrigatória na janela capturada.",
                        );
                    }
                    if status.process_loopback_reduced {
                        let reason = status
                            .process_loopback_reason
                            .as_deref()
                            .unwrap_or("Application Loopback por PID indisponível (requer Windows 11 / build >= 20348).");
                        ui.colored_label(
                            egui::Color32::from_rgb(235, 175, 55),
                            format!("⚠ Modo reduzido (vídeo + microfone): {reason}"),
                        );
                    }
                    if let Some(diagnostic) = &status.capture_diagnostic {
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 85, 85),
                            format!("Diagnóstico de captura: {diagnostic}"),
                        );
                    }
                }
            });

            ui.add_space(6.0);

            match self.active_tab {
                UiTab::Timeline => {
                    let viewport_w = ui.available_width();
                    self.prefetch_visible_thumbnails(viewport_w);

                    let timeline_events = render_timeline_panel(
                        ui,
                        &mut self.timeline,
                        &mut self.preview_mgr,
                        self.export_ctrl.requested_in_ms,
                        self.export_ctrl.requested_out_ms,
                        self.export_ctrl.snapped_in_ms,
                        self.export_ctrl.snapped_out_ms,
                    );

                    for ev in timeline_events {
                        match ev {
                            TimelineUiEvent::ReloadWindow => self.reload_timeline_window(),
                            TimelineUiEvent::LoadNextPage => {
                                let cursor = self.timeline.next_cursor;
                                self.load_timeline_page(cursor);
                            }
                            TimelineUiEvent::SelectSession {
                                session_id,
                                game_name,
                            } => {
                                if let Some((min_ms, max_ms)) =
                                    self.timeline.session_bounds_ms(session_id)
                                {
                                    let out_ms = max_ms
                                        .min(min_ms.saturating_add(30_000))
                                        .max(min_ms.saturating_add(1));
                                    let mut disp = PipeDispatcher {
                                        config: &self.config,
                                        client: &mut self.client,
                                    };
                                    let _ = self.export_ctrl.update_selection(
                                        &mut disp,
                                        &mut self.lifecycle,
                                        session_id,
                                        game_name,
                                        min_ms,
                                        out_ms,
                                    );
                                }
                                self.refresh_visible_thumbnails_descriptors();
                            }
                            TimelineUiEvent::SelectionChanged {
                                session_id,
                                game_name,
                                in_ms,
                                out_ms,
                            } => {
                                let mut disp = PipeDispatcher {
                                    config: &self.config,
                                    client: &mut self.client,
                                };
                                let _ = self.export_ctrl.update_selection(
                                    &mut disp,
                                    &mut self.lifecycle,
                                    session_id,
                                    game_name,
                                    in_ms,
                                    out_ms,
                                );
                            }
                        }
                    }

                    ui.add_space(6.0);

                    let pause_analysis = self
                        .export_ctrl
                        .session_id
                        .map(|sid| {
                            analyze_selection_pauses(
                                &self.timeline.entries,
                                sid,
                                self.export_ctrl.requested_in_ms,
                                self.export_ctrl.requested_out_ms,
                            )
                        })
                        .unwrap_or_default();

                    let drive_compiled = self
                        .status
                        .as_ref()
                        .is_some_and(|s| s.drive_compiled);

                    if let Some(exp_action) = render_export_controls(
                        ui,
                        &mut self.export_ctrl,
                        drive_compiled,
                        pause_analysis.run_count,
                        pause_analysis.compacted_pause_ms,
                        pause_analysis.requires_split_fallback,
                    ) {
                        match exp_action {
                            ExportUiAction::PlanPreview(mode) => {
                                let out_path = self.build_output_path(mode);
                                let strategy = self.export_ctrl.multi_run_strategy;
                                let mut disp = PipeDispatcher {
                                    config: &self.config,
                                    client: &mut self.client,
                                };
                                let _ = self.export_ctrl.plan_current_selection(
                                    &mut disp,
                                    &mut self.lifecycle,
                                    out_path,
                                    mode,
                                    strategy,
                                    None,
                                    None,
                                );
                                self.refresh_status();
                            }
                            ExportUiAction::SplitButton(split_action) => {
                                let out_path = self.build_output_path(split_action.export_mode());
                                let mut disp = PipeDispatcher {
                                    config: &self.config,
                                    client: &mut self.client,
                                };
                                let _ = self.export_ctrl.dispatch_split_button(
                                    &mut disp,
                                    &mut self.lifecycle,
                                    split_action,
                                    out_path,
                                    None,
                                    false,
                                );
                                self.refresh_status();
                                self.refresh_exports_list();
                            }
                            ExportUiAction::ConfirmActivePlan => {
                                let mut disp = PipeDispatcher {
                                    config: &self.config,
                                    client: &mut self.client,
                                };
                                let _ = self.export_ctrl.confirm_active_plan(
                                    &mut disp,
                                    &mut self.lifecycle,
                                    false,
                                );
                                self.refresh_status();
                                self.refresh_exports_list();
                            }
                            ExportUiAction::CancelActivePlan => {
                                let mut disp = PipeDispatcher {
                                    config: &self.config,
                                    client: &mut self.client,
                                };
                                let _ = self
                                    .export_ctrl
                                    .cancel_active_plan(&mut disp, &mut self.lifecycle);
                                self.refresh_status();
                            }
                            ExportUiAction::SwitchStrategy(strategy) => {
                                let mut disp = PipeDispatcher {
                                    config: &self.config,
                                    client: &mut self.client,
                                };
                                let _ = self.export_ctrl.set_multi_run_strategy(
                                    &mut disp,
                                    &mut self.lifecycle,
                                    strategy,
                                );
                                self.refresh_status();
                            }
                            ExportUiAction::CancelExportJob(_) | ExportUiAction::RefreshExports => {}
                        }
                    }
                }
                UiTab::Exports => {
                    if let Some(exp_action) =
                        render_exports_history_panel(ui, &self.exports_history)
                    {
                        match exp_action {
                            ExportUiAction::CancelExportJob(export_id) => {
                                match self.send_command(IpcCommand::CancelExport { export_id }) {
                                    Ok(IpcResponsePayload::ExportCancelled { .. }) => {
                                        self.feedback = format!("Exportação #{export_id} cancelada.");
                                    }
                                    Ok(IpcResponsePayload::Error(err)) => {
                                        self.feedback = format!("Erro ao cancelar: {err}");
                                    }
                                    _ => {}
                                }
                                self.refresh_status();
                                self.refresh_exports_list();
                            }
                            ExportUiAction::RefreshExports => self.refresh_exports_list(),
                            _ => {}
                        }
                    }
                }
                UiTab::Settings => {
                    let discord_compiled = self
                        .status
                        .as_ref()
                        .is_some_and(|s| s.discord_rpc_compiled);
                    let drive_compiled = self
                        .status
                        .as_ref()
                        .is_some_and(|s| s.drive_compiled);

                    if let Some(set_action) = render_settings_panel(
                        ui,
                        &mut self.settings,
                        discord_compiled,
                        drive_compiled,
                    ) {
                        match set_action {
                            SettingsUiAction::SaveConfig {
                                expected_revision,
                                patch,
                            } => {
                                match self.send_command(IpcCommand::SetConfig {
                                    expected_revision,
                                    patch,
                                }) {
                                    Ok(IpcResponsePayload::ConfigUpdated { config }) => {
                                        let shortcuts = self.settings.shortcuts.clone();
                                        let games = self.settings.known_games.clone();
                                        let managed = self.settings.managed_bytes;
                                        let free = self.settings.free_volume_bytes;
                                        self.settings = SettingsDraft::from_config(
                                            config, shortcuts, games, managed, free,
                                        );
                                        self.settings.status_message =
                                            "Configurações salvas no daemon.".to_string();
                                    }
                                    Ok(IpcResponsePayload::Error(err)) => {
                                        self.settings.status_message = format!("Erro ao salvar: {err}");
                                    }
                                    Err(err) => {
                                        self.settings.status_message = format!("Erro IPC: {err}");
                                    }
                                    _ => {}
                                }
                            }
                            SettingsUiAction::ReloadConfig => self.refresh_config(),
                            SettingsUiAction::TestOptionalService(service) => {
                                match self.send_command(IpcCommand::Connect { service }) {
                                    Ok(IpcResponsePayload::Error(err)) => {
                                        self.settings.status_message =
                                            format!("Fronteira IPC: {err}");
                                    }
                                    Ok(other) => {
                                        self.settings.status_message = format!("Resposta: {other:?}");
                                    }
                                    Err(err) => {
                                        self.settings.status_message = format!("Erro IPC: {err}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

/// Executa o shell gráfico `--ui` travado em `wgpu` DX12 + `PowerPreference::LowPower`.
pub fn run_ui(config: UiLaunchConfig) -> Result<(), String> {
    let options = build_ui_native_options();
    eframe::run_native(
        "Izanagi",
        options,
        Box::new(move |cc| {
            #[cfg(windows)]
            if config.daemon_pid != 0 {
                use windows::Win32::{Foundation::CloseHandle, System::Threading::*};
                let parent = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, config.daemon_pid) }?;
                let context = cc.egui_ctx.clone();
                let raw = parent.0 as usize;
                std::thread::spawn(move || {
                    let parent = windows::Win32::Foundation::HANDLE(raw as _);
                    unsafe {
                        let _ = WaitForSingleObject(parent, INFINITE);
                        let _ = CloseHandle(parent);
                    }
                    context.send_viewport_cmd(egui::ViewportCommand::Close);
                });
            }
            Ok(Box::new(IzanagiUiApp::new(config)))
        }),
    )
    .map_err(|err| format!("falha ao executar interface eframe/wgpu DX12: {err}"))
}
