pub mod dialogs;
pub mod export;
pub mod preview;
pub mod settings;
pub mod timeline;
pub mod video_preview;

pub use dialogs::{
    enumerate_open_windows, DialogOutcome, DialogRequest, DialogTarget, NativeDialogController,
    OpenWindowEntry,
};
pub use export::{
    format_ms_short, render_export_controls, render_exports_history_panel,
    render_steam_transport_and_export_bar, ActiveExportPlan, ExportIpcDispatcher,
    ExportSplitAction, ExportUiAction, RouterExportDispatcher, SelectionExportController,
    SplitButtonOutcome,
};
pub use preview::{
    find_nearest_thumbnail, find_nearest_thumbnail_within, sample_tile_thumbnail_descriptors,
    AsyncThumbnailDecoder, CachedGpuTexture, DecodedThumbnailRgba, NearestThumbnailMatch,
    PreviewTextureManager, ThumbnailCacheStats, ThumbnailLruCache, DEFAULT_DECODE_QUEUE_CAPACITY,
    DEFAULT_THUMBNAIL_LRU_CAPACITY,
};
pub use settings::{
    dedup_exe_list_case_insensitive, render_settings_panel, MicTestUiState, SettingsDraft,
    SettingsUiAction,
};
pub use timeline::{
    analyze_selection_pauses, apply_trim_in_drag, apply_trim_out_drag, apply_trim_range_shift,
    color32_from_rgb, compute_trim_handle_hitboxes, create_clip_around_playhead,
    estimate_selection_bytes_local, format_bytes_pt_br, format_duration_compact,
    format_timeline_clock, format_trim_summary, render_timeline_panel, zoom_around_anchor_px,
    PauseCrossingAnalysis, TimelineDragMode, TimelineState, TimelineUiEvent, TimelineVisualMap,
    TrimSummaryText, VisualGapMarker, VisualRunSpan, DEFAULT_CLIP_SELECTION_MS,
    DEFAULT_TIMELINE_PAGE_LIMIT, DEFAULT_ZOOM_MS_PER_PX, MAX_ZOOM_MS_PER_PX,
    MIN_TRIM_DURATION_MS, MIN_TRIM_HANDLE_HIT_PX, MIN_ZOOM_MS_PER_PX,
};
pub use video_preview::{AsyncVideoPreviewPlayer, VideoViewportAction};

use crate::ipc::pipe::{NamedPipeClient, PipeError};
use crate::ipc::protocol::{
    DaemonStatusSnapshot, IpcCommand, IpcResponsePayload, SuggestedGameAction,
};
use crate::logging::log;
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
        centered: true,
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: build_ui_wgpu_configuration(),
        viewport: egui::ViewportBuilder::default()
            .with_title("Izanagi")
            .with_visible(true)
            .with_active(true)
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
    client: &'a mut Option<NamedPipeClient>,
}

impl ExportIpcDispatcher for PipeDispatcher<'_> {
    fn dispatch(&mut self, command: IpcCommand) -> Result<IpcResponsePayload, String> {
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

/// Determina se a interface deve exibir a tela cheia de "Conectando ao daemon local...".
/// Só bloqueia a tela inteira no boot inicial (antes da primeira conexão bem-sucedida).
/// Em timeouts/quedas transitórias do Named Pipe, preserva timeline, player e corte intactos
/// com aviso discreto no topo enquanto reconecta em segundo plano.
pub fn should_show_fullscreen_connecting_overlay(
    has_client: bool,
    has_cached_status: bool,
) -> bool {
    !has_client && !has_cached_status
}

struct IzanagiUiApp {
    config: UiLaunchConfig,
    client: Option<NamedPipeClient>,
    connecting: Option<crossbeam_channel::Receiver<Result<Connection, String>>>,
    retry_at: std::time::Instant,
    first_frame: bool,
    last_open_request: Option<u64>,
    last_poll: std::time::Instant,
    last_exports_poll: std::time::Instant,
    status: Option<DaemonStatusSnapshot>,
    lifecycle: UiLifecycleState,
    active_tab: UiTab,
    prev_tab: UiTab,
    timeline: TimelineState,
    preview_mgr: PreviewTextureManager,
    video_preview: AsyncVideoPreviewPlayer,
    export_ctrl: SelectionExportController,
    exports_history: Vec<ExportOutcomeRecord>,
    settings: SettingsDraft,
    mic_test: MicTestUiState,
    last_mic_poll: std::time::Instant,
    last_seen_segment_id: i64,
    last_seen_ready_count: u64,
    last_seen_storage_gen: u64,
    loaded_media_layout_key: Option<(i64, i64, u64)>,
    thumbnails_loaded_key: Option<(i64, i64, u64)>,
    last_thumb_prefetch: std::time::Instant,
    pan_cancelled_in_flight: bool,
    timeline_needs_refresh: bool,
    dialogs: NativeDialogController,
    save_last_seconds: u32,
    feedback: String,
    pending_close_command: bool,
}

fn current_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn launcher_client(pipe: &str) -> Result<NamedPipeClient, String> {
    NamedPipeClient::connect_and_authenticate(pipe, "", Duration::from_millis(350))
        .map_err(|e| e.to_string())
}

// O aceite do pedido não garante que o filho conseguiu criar a superfície.
pub fn request_window(mut client: NamedPipeClient) -> Result<(), String> {
    let pid = client.daemon_pid().ok_or("PID ausente")?;
    // Após atualizar o executável, um daemon antigo ainda pode estar residente.
    // Não o instrua a lançar sua própria cópia a cada tentativa de reconexão.
    let probe = client
        .send_command(IpcCommand::UiWindowStatus { request_count: 0 })
        .map_err(|e| e.to_string())?;
    if !matches!(probe.payload, IpcResponsePayload::UiWindowStatus { .. }) {
        return Err("Daemon incompatível. Saia pela bandeja e abra a versão atual.".into());
    }
    let resp = client
        .open_ui_with_foreground_handoff(pid)
        .map_err(|e| e.to_string())?;
    let IpcResponsePayload::UiOpenAccepted { request_count, .. } = resp.payload else {
        return Err(format!("OpenUi recusado: {:?}", resp.payload));
    };
    log(format!("OpenUi aceito pid={pid} pedido={request_count}"));
    let deadline = std::time::Instant::now() + Duration::from_secs(12);
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        match client
            .send_command(IpcCommand::UiWindowStatus { request_count })
            .map_err(|e| e.to_string())?
            .payload
        {
            IpcResponsePayload::UiWindowStatus { visible: true } => {
                log("Abertura confirmada pelo daemon");
                return Ok(());
            }
            IpcResponsePayload::UiWindowStatus { visible: false } => {}
            _ => {
                return Err("Daemon incompatível. Saia pela bandeja e abra a versão atual.".into())
            }
        }
    }
    // O daemon já aceitou OpenUi; evita abrir uma segunda janela desconectada em corrida.
    log("OpenUi aceito pelo daemon (confirmação visual expirou); evitando segunda instância local.");
    Ok(())
}

enum Connection {
    Connected(NamedPipeClient, DaemonStatusSnapshot),
    Delegated,
}

impl IzanagiUiApp {
    fn reconnect(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.connecting {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(crossbeam_channel::TryRecvError::Empty) => return,
                Err(_) => Err("Tentativa interrompida".into()),
            };
            self.connecting = None;
            match result {
                Ok(Connection::Connected(client, status)) => {
                    log(format!("IPC conectado ao daemon pid={}", status.daemon_pid));
                    let preserve_existing_timeline = !self.timeline.entries.is_empty()
                        && status.storage_generation == self.last_seen_storage_gen;
                    self.last_seen_segment_id = status.latest_segment_id;
                    self.last_seen_ready_count = status.ready_segments_count;
                    self.last_seen_storage_gen = status.storage_generation;
                    self.client = Some(client);
                    self.status = Some(status);
                    self.feedback = "Conectado ao daemon".into();
                    self.refresh_config(false);
                    if preserve_existing_timeline {
                        self.refresh_timeline_incremental();
                    } else {
                        self.reload_timeline_window();
                    }
                    self.refresh_exports_list();
                    return;
                }
                Ok(Connection::Delegated) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                Err(e) => {
                    let msg = format!("Desconectado. Reconectando... {e}");
                    if self.feedback != msg {
                        log(&msg);
                    }
                    self.feedback = msg;
                    self.retry_at = std::time::Instant::now() + Duration::from_secs(2);
                }
            }
        }
        if self.client.is_some() || std::time::Instant::now() < self.retry_at {
            return;
        }
        let config = self.config.clone();
        let ctx = ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.connecting = Some(rx);
        std::thread::spawn(move || {
            let result = (|| -> Result<Connection, String> {
                if config.auth_token.is_empty() {
                    request_window(launcher_client(&config.pipe_name)?)?;
                    return Ok(Connection::Delegated);
                }
                let mut client = NamedPipeClient::connect_expected(
                    &config.pipe_name,
                    &config.auth_token,
                    Duration::from_secs(2),
                    config.daemon_pid,
                )
                .map_err(|e| e.to_string())?;
                match client
                    .send_command(IpcCommand::GetStatus)
                    .map_err(|e| e.to_string())?
                    .payload
                {
                    IpcResponsePayload::Status(status) => Ok(Connection::Connected(client, status)),
                    _ => Err("Resposta de status inválida".into()),
                }
            })();
            if tx.send(result).is_ok() {
                ctx.request_repaint();
            }
        });
    }
}

impl IzanagiUiApp {
    fn new(config: UiLaunchConfig) -> Self {
        let save_last_seconds = config.default_save_last_seconds.max(1);
        let now_ms = current_utc_ms();
        let now_instant = std::time::Instant::now();
        Self {
            config,
            client: None,
            connecting: None,
            retry_at: now_instant,
            first_frame: true,
            last_open_request: None,
            last_poll: now_instant,
            last_exports_poll: now_instant,
            status: None,
            lifecycle: UiLifecycleState::new(),
            active_tab: UiTab::Timeline,
            prev_tab: UiTab::Timeline,
            timeline: TimelineState::new(now_ms),
            preview_mgr: PreviewTextureManager::new(DEFAULT_THUMBNAIL_LRU_CAPACITY),
            video_preview: AsyncVideoPreviewPlayer::new(),
            export_ctrl: SelectionExportController::new(),
            exports_history: Vec::new(),
            settings: SettingsDraft::default(),
            mic_test: MicTestUiState::default(),
            last_mic_poll: now_instant,
            last_seen_segment_id: 0,
            last_seen_ready_count: 0,
            last_seen_storage_gen: 0,
            loaded_media_layout_key: None,
            thumbnails_loaded_key: None,
            last_thumb_prefetch: now_instant
                .checked_sub(Duration::from_millis(200))
                .unwrap_or(now_instant),
            pan_cancelled_in_flight: false,
            timeline_needs_refresh: false,
            dialogs: NativeDialogController::new(),
            save_last_seconds,
            feedback: "Conectando ao daemon local...".to_string(),
            pending_close_command: false,
        }
    }

    fn send_command(&mut self, command: IpcCommand) -> Result<IpcResponsePayload, String> {
        let mut disp = PipeDispatcher {
            client: &mut self.client,
        };
        disp.dispatch(command)
    }

    fn refresh_all(&mut self) {
        self.refresh_status();
        self.refresh_config(false);
        self.reload_timeline_window();
        self.refresh_exports_list();
    }

    fn refresh_status(&mut self) {
        match self.send_command(IpcCommand::GetStatus) {
            Ok(IpcResponsePayload::Status(snapshot)) => {
                let storage_swapped = snapshot.storage_generation != self.last_seen_storage_gen;
                let segments_changed = snapshot.latest_segment_id != self.last_seen_segment_id
                    || snapshot.ready_segments_count != self.last_seen_ready_count;

                self.last_seen_storage_gen = snapshot.storage_generation;
                self.last_seen_segment_id = snapshot.latest_segment_id;
                self.last_seen_ready_count = snapshot.ready_segments_count;
                self.status = Some(snapshot);

                if self.feedback.is_empty() {
                    self.feedback = "Conectado ao daemon local via Named Pipe.".to_string();
                }

                if storage_swapped {
                    self.preview_mgr.clear_all();
                    self.video_preview.clear();
                    self.loaded_media_layout_key = None;
                    self.thumbnails_loaded_key = None;
                    self.timeline = TimelineState::new(current_utc_ms());
                    self.export_ctrl = SelectionExportController::new();
                    self.refresh_config(false);
                    self.reload_timeline_window();
                    self.refresh_exports_list();
                } else if segments_changed {
                    if self.active_tab == UiTab::Timeline {
                        self.refresh_timeline_incremental();
                    } else {
                        self.timeline_needs_refresh = true;
                    }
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

    fn refresh_config(&mut self, force: bool) {
        match self.send_command(IpcCommand::GetConfig) {
            Ok(IpcResponsePayload::Config {
                config,
                shortcuts,
                games,
                managed_bytes,
                free_volume_bytes,
            }) => {
                if force {
                    self.settings = SettingsDraft::from_config(
                        config,
                        shortcuts,
                        games,
                        managed_bytes,
                        free_volume_bytes,
                    );
                    self.settings
                        .set_feedback("Configurações recarregadas do daemon.", false);
                } else {
                    self.settings.apply_remote_config_if_clean(
                        config,
                        shortcuts,
                        games,
                        managed_bytes,
                        free_volume_bytes,
                    );
                }
            }
            Ok(IpcResponsePayload::Error(err)) if force => {
                self.settings
                    .set_feedback(format!("Erro ao recarregar: {err}"), true);
            }
            Err(err) if force => {
                self.settings
                    .set_feedback(format!("Erro IPC ao recarregar: {err}"), true);
            }
            _ => {}
        }
    }

    fn pump_native_dialog(&mut self) {
        let Some(outcome) = self.dialogs.poll() else {
            return;
        };
        match outcome {
            DialogOutcome::FolderPicked {
                target: DialogTarget::BufferRoot,
                path,
            } => {
                let display = path.display().to_string();
                self.settings.set_buffer_root(path);
                self.settings.set_feedback(
                    format!("Pasta do buffer selecionada ({display}). Clique em Salvar configurações."),
                    false,
                );
            }
            DialogOutcome::FolderPicked {
                target: DialogTarget::ExportRoot,
                path,
            } => {
                let display = path.display().to_string();
                self.settings.set_export_root(path);
                self.settings.set_feedback(
                    format!("Pasta de exports selecionada ({display}). Clique em Salvar configurações."),
                    false,
                );
            }
            DialogOutcome::FolderPicked { .. } => {}
            DialogOutcome::ExecutablesPicked { target, paths } => {
                let mut added = 0usize;
                for path in paths {
                    let raw = path.to_string_lossy().to_string();
                    let ok = match target {
                        DialogTarget::Allowlist => self.settings.add_allowlist_entry(&raw),
                        DialogTarget::Blocklist => self.settings.add_blocklist_entry(&raw),
                        _ => false,
                    };
                    if ok {
                        added += 1;
                    }
                }
                let list_name = match target {
                    DialogTarget::Allowlist => "Allowlist",
                    DialogTarget::Blocklist => "Blocklist",
                    _ => "lista",
                };
                if added > 0 {
                    self.settings.set_feedback(
                        format!(
                            "{added} executável(is) adicionado(s) à {list_name}. Clique em Salvar configurações."
                        ),
                        false,
                    );
                } else {
                    self.settings.set_feedback(
                        format!("Os executáveis selecionados já estavam na {list_name}."),
                        false,
                    );
                }
            }
            DialogOutcome::Cancelled { .. } => {}
            DialogOutcome::Error { message, .. } => {
                log(format!("Erro no seletor nativo: {message}"));
                self.settings.set_feedback(message, true);
            }
        }
    }

    fn reload_timeline_window(&mut self) {
        self.timeline_needs_refresh = false;
        self.loaded_media_layout_key = None;
        self.thumbnails_loaded_key = None;
        let now_ms = current_utc_ms();
        self.timeline.window_end_utc_ms = now_ms.saturating_add(60_000);
        self.timeline.clear_entries();
        self.load_timeline_pages_up_to(None, 6);

        // Se a janela inicial (ex.: últimas 2h) veio vazia mas o SQLite possui segmentos prontos,
        // amplia automaticamente a janela UTC para carregar os segmentos existentes sem ficar preso em 0.
        if self.timeline.entries.is_empty()
            && self
                .status
                .as_ref()
                .is_some_and(|s| s.ready_segments_count > 0)
        {
            self.timeline.window_start_utc_ms = 0;
            self.timeline.window_end_utc_ms = now_ms.saturating_add(60_000);
            self.load_timeline_pages_up_to(None, 6);
            if let (Some(first), Some(last)) =
                (self.timeline.entries.first(), self.timeline.entries.last())
            {
                self.timeline.window_start_utc_ms =
                    first.segment.start_utc_ms.saturating_sub(60_000);
                self.timeline.window_end_utc_ms = last
                    .segment
                    .end_utc_ms
                    .saturating_add(60_000)
                    .max(now_ms.saturating_add(60_000));
            }
        }

        if let Some(sel_sid) = self.timeline.selected_session_id {
            let still_present = self
                .timeline
                .entries
                .iter()
                .any(|e| e.segment.session_id == sel_sid);
            if !still_present {
                self.timeline.selected_session_id =
                    self.timeline.entries.last().map(|e| e.segment.session_id);
                self.timeline.mark_session_changed();
            }
        }

        self.sync_session_open_state();
        self.refresh_visible_thumbnails_descriptors();
        self.sync_video_preview_layout();
    }

    /// Atualiza novos segmentos selados (`ready`) durante gravação ao vivo ou reconexão transitória
    /// SEM resetar nem deslocar playhead, zoom ou corte se o usuário já estiver navegando/editando.
    fn refresh_timeline_incremental(&mut self) {
        if self.timeline.entries.is_empty() {
            self.reload_timeline_window();
            return;
        }
        self.timeline_needs_refresh = false;
        let now_ms = current_utc_ms();
        self.timeline.window_end_utc_ms = now_ms.saturating_add(60_000);

        let tail_from_utc = self
            .timeline
            .entries
            .last()
            .map(|e| e.segment.start_utc_ms.saturating_sub(5_000))
            .unwrap_or(self.timeline.window_start_utc_ms);

        let mut cursor = None;
        for _ in 0..4 {
            match self.send_command(IpcCommand::QueryTimeline {
                from_utc_ms: tail_from_utc,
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
                    if !has_more || next_cursor.is_none() {
                        break;
                    }
                    cursor = next_cursor;
                }
                Ok(IpcResponsePayload::Error(err)) => {
                    self.feedback = format!("Erro ao atualizar timeline: {err}");
                    break;
                }
                _ => break,
            }
        }

        if let Some(sid) = self.timeline.selected_session_id {
            // Se o usuário ainda NÃO navegou/deu zoom/marcou corte nesta sessão e não está reproduzindo,
            // mantém o playhead acompanhando o fim do último segmento já selado (`ready`).
            if !self.timeline.has_user_interacted(sid)
                && !self.export_ctrl.has_valid_selection()
                && !self.video_preview.is_playing()
            {
                if let Some((_, max_ms)) = self.timeline.session_bounds_ms(sid) {
                    self.timeline.playhead_ms = max_ms;
                }
            }
        } else {
            self.sync_session_open_state();
        }

        self.update_local_export_estimate();
        self.refresh_visible_thumbnails_descriptors();
        self.sync_video_preview_layout();
    }

    fn load_timeline_pages_up_to(
        &mut self,
        initial_cursor: Option<crate::store::index::TimelineCursor>,
        max_pages: usize,
    ) {
        let mut cursor = initial_cursor;
        for _ in 0..max_pages.max(1) {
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
                    if !has_more || next_cursor.is_none() {
                        break;
                    }
                    cursor = next_cursor;
                }
                Ok(IpcResponsePayload::Error(err)) => {
                    self.feedback = format!("Erro ao paginar timeline: {err}");
                    break;
                }
                _ => break,
            }
        }
    }

    fn load_timeline_page(&mut self, cursor: Option<crate::store::index::TimelineCursor>) {
        self.load_timeline_pages_up_to(cursor, 1);
    }

    /// Abre a sessão selecionada no fim do último segmento selado (`ready`), sem pré-travar
    /// corte `00:00 -> 00:30` e sem disparar `PlanExport` em segundo plano.
    fn sync_session_open_state(&mut self) {
        let Some(sid) = self.timeline.selected_session_id else {
            return;
        };
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            return;
        };
        let game_name = self
            .timeline
            .session_entries(sid)
            .first()
            .map(|e| e.game_display_name.clone())
            .unwrap_or_else(|| format!("Sessão #{sid}"));

        if self.export_ctrl.session_id == Some(sid) && self.export_ctrl.has_valid_selection() {
            self.timeline.playhead_ms = self.timeline.playhead_ms.clamp(min_ms, max_ms);
            self.update_local_export_estimate();
            return;
        }

        if !self.timeline.has_user_interacted(sid) {
            self.timeline.playhead_ms = max_ms;
        } else {
            self.timeline.playhead_ms = self.timeline.playhead_ms.clamp(min_ms, max_ms);
        }

        let mut disp = PipeDispatcher {
            client: &mut self.client,
        };
        let _ = self
            .export_ctrl
            .set_session_without_trim(&mut disp, &mut self.lifecycle, sid, game_name);
    }

    fn update_local_export_estimate(&mut self) {
        if let Some(sid) = self.export_ctrl.session_id {
            if self.export_ctrl.has_valid_selection() {
                self.export_ctrl.local_estimated_bytes = estimate_selection_bytes_local(
                    &self.timeline.entries,
                    sid,
                    self.export_ctrl.requested_in_ms,
                    self.export_ctrl.requested_out_ms,
                );
                return;
            }
        }
        self.export_ctrl.local_estimated_bytes = None;
    }

    fn sync_video_preview_layout(&mut self) {
        let Some(sid) = self.timeline.selected_session_id else {
            self.loaded_media_layout_key = None;
            self.video_preview.clear();
            return;
        };
        let key = (sid, self.last_seen_segment_id, self.last_seen_storage_gen);
        if self.loaded_media_layout_key == Some(key)
            && self.video_preview.loaded_session_id() == Some(sid)
        {
            return;
        }
        // Durante reprodução ativa da mesma sessão, não interrompe o decoder para recarregar novos segmentos ao vivo.
        if self.video_preview.loaded_session_id() == Some(sid) && self.video_preview.is_playing() {
            return;
        }
        if let Ok(IpcResponsePayload::SessionMediaLayout {
            session_id,
            init_abs_path,
            width,
            height,
            segments,
        }) = self.send_command(IpcCommand::GetSessionMediaLayout { session_id: sid })
        {
            let layout = crate::media::SessionMediaLayout {
                session_id,
                init_path: PathBuf::from(init_abs_path),
                width,
                height,
                segments: segments
                    .into_iter()
                    .map(|s| crate::media::PreviewSegmentSource {
                        segment_id: s.segment_id,
                        seq: s.seq,
                        run_no: s.run_no,
                        start_ms: s.start_ms,
                        end_ms: s.end_ms,
                        path: PathBuf::from(s.abs_path),
                    })
                    .collect(),
            };
            self.loaded_media_layout_key = Some(key);
            self.video_preview
                .set_session_layout(layout, self.timeline.playhead_ms);
        }
    }

    fn cancel_timeline_plan_if_any(&mut self) {
        if self.export_ctrl.active_plan().is_some() {
            let mut disp = PipeDispatcher {
                client: &mut self.client,
            };
            let _ = self
                .export_ctrl
                .cancel_active_plan(&mut disp, &mut self.lifecycle);
        }
    }

    fn select_timeline_session(&mut self, session_id: i64, game_name: String) {
        self.video_preview.pause();
        self.loaded_media_layout_key = None;
        self.thumbnails_loaded_key = None;
        self.timeline.selected_session_id = Some(session_id);
        self.timeline.mark_session_changed();
        if let Some((_, max_ms)) = self.timeline.session_bounds_ms(session_id) {
            self.timeline.playhead_ms = max_ms;
            let mut disp = PipeDispatcher {
                client: &mut self.client,
            };
            let _ = self.export_ctrl.set_session_without_trim(
                &mut disp,
                &mut self.lifecycle,
                session_id,
                game_name,
            );
        }
        self.refresh_visible_thumbnails_descriptors();
        self.sync_video_preview_layout();
    }

    /// Cria um clipe de 30 s ao redor do playhead (`Selecionar clipe` / tecla `C`) e aproxima
    /// o zoom suavemente sobre o trecho para ajuste confortável das alças In/Out.
    fn select_clip_around_playhead(&mut self) {
        let Some(sid) = self.timeline.selected_session_id else {
            return;
        };
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            return;
        };
        if self.video_preview.is_playing() {
            self.video_preview.pause();
        }
        let game_name = self
            .timeline
            .session_entries(sid)
            .first()
            .map(|e| e.game_display_name.clone())
            .unwrap_or_else(|| self.export_ctrl.game_name.clone());
        let (in_ms, out_ms) = create_clip_around_playhead(
            self.timeline.playhead_ms,
            min_ms,
            max_ms,
            DEFAULT_CLIP_SELECTION_MS,
        );
        let mut disp = PipeDispatcher {
            client: &mut self.client,
        };
        let _ = self.export_ctrl.update_selection(
            &mut disp,
            &mut self.lifecycle,
            sid,
            game_name,
            in_ms,
            out_ms,
        );
        self.update_local_export_estimate();
        self.timeline.mark_user_interacted(sid);
        let vw = self.timeline.last_viewport_width_px;
        self.timeline.focus_range(in_ms, out_ms, vw);
    }

    fn set_trim_in_at_playhead(&mut self) {
        let Some(sid) = self.timeline.selected_session_id else {
            return;
        };
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            return;
        };
        let proposed_out = if self.export_ctrl.has_valid_selection()
            && self.export_ctrl.requested_out_ms > self.timeline.playhead_ms
        {
            self.export_ctrl.requested_out_ms
        } else {
            self.timeline
                .playhead_ms
                .saturating_add(DEFAULT_CLIP_SELECTION_MS)
                .min(max_ms)
        };
        let (new_in, new_out) =
            apply_trim_in_drag(self.timeline.playhead_ms, proposed_out, min_ms, max_ms);
        let game_name = self.export_ctrl.game_name.clone();
        let mut disp = PipeDispatcher {
            client: &mut self.client,
        };
        let _ = self.export_ctrl.update_selection(
            &mut disp,
            &mut self.lifecycle,
            sid,
            game_name,
            new_in,
            new_out,
        );
        self.update_local_export_estimate();
        self.timeline.mark_user_interacted(sid);
    }

    fn set_trim_out_at_playhead(&mut self) {
        let Some(sid) = self.timeline.selected_session_id else {
            return;
        };
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            return;
        };
        let proposed_in = if self.export_ctrl.has_valid_selection()
            && self.export_ctrl.requested_in_ms < self.timeline.playhead_ms
        {
            self.export_ctrl.requested_in_ms
        } else {
            self.timeline
                .playhead_ms
                .saturating_sub(DEFAULT_CLIP_SELECTION_MS)
                .max(min_ms)
        };
        let (new_in, new_out) =
            apply_trim_out_drag(proposed_in, self.timeline.playhead_ms, min_ms, max_ms);
        let game_name = self.export_ctrl.game_name.clone();
        let mut disp = PipeDispatcher {
            client: &mut self.client,
        };
        let _ = self.export_ctrl.update_selection(
            &mut disp,
            &mut self.lifecycle,
            sid,
            game_name,
            new_in,
            new_out,
        );
        self.update_local_export_estimate();
        self.timeline.mark_user_interacted(sid);
    }

    fn seek_playhead_to(&mut self, target_ms: u64) {
        let Some(sid) = self.timeline.selected_session_id else {
            return;
        };
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            return;
        };
        let clamped = target_ms.clamp(min_ms, max_ms);
        self.timeline.playhead_ms = clamped;
        self.timeline.mark_user_interacted(sid);
        self.video_preview.request_seek(sid, clamped);
    }

    fn toggle_video_playback(&mut self) {
        if self.video_preview.is_playing() {
            self.video_preview.pause();
            return;
        }
        let Some(sid) = self.timeline.selected_session_id else {
            return;
        };
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            return;
        };
        self.timeline.mark_user_interacted(sid);
        if self.video_preview.loaded_session_id() != Some(sid) {
            self.sync_video_preview_layout();
        }
        let (play_min, play_max) = if self.export_ctrl.has_valid_selection()
            && self.timeline.playhead_ms >= self.export_ctrl.requested_in_ms
            && self.timeline.playhead_ms <= self.export_ctrl.requested_out_ms
        {
            (
                self.export_ctrl.requested_in_ms.clamp(min_ms, max_ms),
                self.export_ctrl.requested_out_ms.clamp(min_ms, max_ms),
            )
        } else {
            (min_ms, max_ms)
        };
        // Se o playhead estiver exatamente no final da sessão (ex.: sessão recém-aberta),
        // volta 10 s ao clicar em Play para reproduzir os momentos finais imediatamente.
        let start_ms = if self.timeline.playhead_ms >= play_max.saturating_sub(250) {
            play_max.saturating_sub(10_000).max(play_min)
        } else {
            self.timeline.playhead_ms
        };
        self.timeline.playhead_ms = start_ms;
        self.video_preview.start_play(start_ms, play_min, play_max);
    }

    fn execute_primary_export(&mut self) {
        self.video_preview.pause();
        if !self.export_ctrl.has_valid_selection() {
            return;
        }
        let mode = self.export_ctrl.selected_mode;
        let strategy = self.export_ctrl.multi_run_strategy;
        if strategy == crate::media::MultiRunStrategy::CompactWithElst {
            self.export_ctrl.multi_run_confirmed = true;
        }
        let can_reuse_plan = self.export_ctrl.active_plan().is_some_and(|p| {
            p.mode == mode
                && p.strategy == strategy
                && p.requested_in_ms == self.export_ctrl.requested_in_ms
                && p.requested_out_ms == self.export_ctrl.requested_out_ms
        });

        let split_action = match mode {
            ExportMode::Mixed => ExportSplitAction::ExportClipMixed,
            ExportMode::Editing => ExportSplitAction::ExportForEditingMultitrack,
        };
        let out_path = self.build_output_path(mode);
        let mut disp = PipeDispatcher {
            client: &mut self.client,
        };
        if can_reuse_plan {
            let _ = self
                .export_ctrl
                .confirm_active_plan(&mut disp, &mut self.lifecycle, false);
        } else {
            let _ = self.export_ctrl.dispatch_split_button(
                &mut disp,
                &mut self.lifecycle,
                split_action,
                out_path,
                None,
                false,
            );
        }
        self.refresh_status();
        self.refresh_exports_list();
    }

    /// Carrega TODOS os descritores de miniaturas da sessão ativa seguindo `next_cursor` (paginação completa),
    /// evitando truncamento em 128 itens para gravações longas (20+ minutos).
    fn refresh_visible_thumbnails_descriptors(&mut self) {
        let Some(sid) = self.timeline.selected_session_id else {
            self.timeline.thumbnails.clear();
            self.thumbnails_loaded_key = None;
            return;
        };
        let key = (sid, self.last_seen_segment_id, self.last_seen_storage_gen);
        if self.thumbnails_loaded_key == Some(key) && !self.timeline.thumbnails.is_empty() {
            return;
        }
        let Some((min_ms, max_ms)) = self.timeline.session_bounds_ms(sid) else {
            self.timeline.thumbnails.clear();
            return;
        };

        let mut all_items = Vec::new();
        let mut cursor = None;
        let mut fetched_any_page = false;
        for _ in 0..16 {
            match self.send_command(IpcCommand::ListThumbnails {
                session_id: sid,
                from_ms: min_ms,
                to_ms: max_ms.saturating_add(1),
                cursor,
                limit: 256,
            }) {
                Ok(IpcResponsePayload::ThumbnailsPage {
                    items,
                    next_cursor,
                    has_more,
                }) => {
                    fetched_any_page = true;
                    all_items.extend(items);
                    if !has_more || next_cursor.is_none() {
                        break;
                    }
                    cursor = next_cursor;
                }
                _ => break,
            }
        }
        if fetched_any_page {
            all_items.sort_by_key(|d| (d.timestamp_ms, d.thumbnail_id));
            all_items.dedup_by_key(|d| d.thumbnail_id);
            self.timeline.thumbnails = all_items;
            self.thumbnails_loaded_key = Some(key);
        }
    }

    /// Amostra uniformemente 1 miniatura por tile visível na viewport (evitando concentrar o batch
    /// nos primeiros 30 s) e aplica debounce/cancelamento durante arraste rápido de pan/zoom.
    fn prefetch_visible_thumbnails(&mut self, viewport_width_px: f32) {
        if self.lifecycle.are_repaints_suspended()
            || self.client.is_none()
            || self.timeline.thumbnails.is_empty()
        {
            return;
        }

        // Durante arraste rápido da barra de pan ou zoom contínuo, cancela pedidos obsoletos
        // fora da janela visível e aguarda ~120 ms de estabilização antes de pedir novo `PreviewBatch`.
        let pan_debouncing = self.timeline.is_pan_dragging
            || self
                .timeline
                .last_viewport_change_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(120));
        if pan_debouncing {
            if !self.pan_cancelled_in_flight {
                self.preview_mgr.cancel_stale_in_flight();
                self.pan_cancelled_in_flight = true;
            }
            return;
        }
        self.pan_cancelled_in_flight = false;

        if self.last_thumb_prefetch.elapsed() < Duration::from_millis(90) {
            return;
        }

        let (vis_from, vis_to) = self.timeline.visible_range_ms(viewport_width_px);
        let tile_count = (viewport_width_px / 96.0_f32).ceil().clamp(6.0_f32, 32.0_f32) as usize;
        let vis_span = vis_to.saturating_sub(vis_from).max(1_000);
        let max_dist_ms = (vis_span / tile_count.max(1) as u64).max(12_000);

        let mut sampled = sample_tile_thumbnail_descriptors(
            &self.timeline.thumbnails,
            vis_from,
            vis_to,
            tile_count,
            max_dist_ms,
        );
        // Inclui também a miniatura mais próxima do playhead (fallback do player 16:9).
        if let Some(ph_match) =
            find_nearest_thumbnail_within(&self.timeline.thumbnails, self.timeline.playhead_ms, 12_000)
        {
            if !sampled
                .iter()
                .any(|d| d.thumbnail_id == ph_match.descriptor.thumbnail_id)
            {
                sampled.push(ph_match.descriptor);
            }
        }

        let missing = self.preview_mgr.sync_viewport_and_collect_missing(
            &sampled,
            self.lifecycle.are_repaints_suspended(),
            10,
        );
        if missing.is_empty() {
            return;
        }
        self.last_thumb_prefetch = std::time::Instant::now();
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

    fn build_output_path(&self, mode: ExportMode) -> String {
        let timestamp = crate::media::format_local_timestamp_for_filename();
        crate::media::build_unique_export_path(
            &self.settings.config.export_root,
            &self.export_ctrl.game_name,
            mode,
            &timestamp,
        )
        .to_string_lossy()
        .into_owned()
    }

    fn stop_mic_test(&mut self) {
        if !self.mic_test.active {
            return;
        }
        self.mic_test.active = false;
        self.mic_test.meter.reset();
        self.mic_test.error = None;
        self.mic_test.using_active_recording = false;
        if self.client.is_some() {
            let _ = self.send_command(IpcCommand::MicTestHeartbeat { active: false });
        }
    }

    fn poll_mic_test(&mut self) {
        if !self.mic_test.active
            || self.active_tab != UiTab::Settings
            || self.lifecycle.are_repaints_suspended()
            || self.client.is_none()
        {
            return;
        }
        let elapsed = self.last_mic_poll.elapsed();
        if elapsed < Duration::from_millis(55) {
            return;
        }
        self.last_mic_poll = std::time::Instant::now();
        match self.send_command(IpcCommand::MicTestHeartbeat { active: true }) {
            Ok(IpcResponsePayload::MicTestLevel {
                active,
                peak_linear,
                device_name,
                error,
                using_active_recording,
            }) => {
                self.mic_test.device_name = device_name;
                self.mic_test.error = error;
                self.mic_test.using_active_recording = using_active_recording;
                if active {
                    self.mic_test.meter.update(
                        peak_linear,
                        self.settings.config.audio.mic_gain,
                        self.settings.config.audio.mic_muted,
                        elapsed.as_millis() as u64,
                    );
                } else {
                    self.mic_test.active = false;
                    self.mic_test.meter.reset();
                }
            }
            Ok(IpcResponsePayload::Error(err)) => {
                self.mic_test.error = Some(err.message);
                self.mic_test.meter.reset();
            }
            Err(err) => {
                self.mic_test.error = Some(err);
                self.mic_test.active = false;
                self.mic_test.meter.reset();
            }
            _ => {}
        }
    }

    fn reveal_in_explorer(&mut self, path: &str) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let sanitized = path.replace('"', "");
            let arg = format!("/select,\"{sanitized}\"");
            if let Err(err) = std::process::Command::new("explorer.exe")
                .raw_arg(arg)
                .spawn()
            {
                let msg = format!("Não foi possível abrir o Explorer para {path}: {err}");
                log(&msg);
                self.feedback = msg;
            }
        }
        #[cfg(not(windows))]
        {
            self.feedback = format!("Mostrar no Explorer disponível apenas no Windows ({path}).");
        }
    }

    fn trigger_send_to_tray_close(&mut self, ctx: &egui::Context) {
        self.stop_mic_test();
        self.video_preview.clear();
        self.preview_mgr.clear_all();
        let mut disp = PipeDispatcher {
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

        // Enquanto minimizada (WM_SIZE / SIZE_MINIMIZED), mantém `--ui` vivo sem repaints,
        // libera o decoder MFT/cache de vídeo e suspende prefetch/VU/uploads GPU.
        if self.lifecycle.are_repaints_suspended() {
            self.stop_mic_test();
            self.video_preview.release_decoder();
            return;
        }

        if self.first_frame {
            self.first_frame = false;
            log(format!("Primeiro quadro {:?}", ctx.screen_rect()));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if self.client.is_none() {
            self.reconnect(ctx);
            if should_show_fullscreen_connecting_overlay(
                self.client.is_some(),
                self.status.is_some(),
            ) {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.heading("Izanagi");
                    ui.label(&self.feedback);
                    ui.spinner();
                });
                ctx.request_repaint_after(Duration::from_millis(250));
                return;
            }
        }
        self.pump_native_dialog();

        if self.client.is_some() {
            let status_poll_ms = if self.status.as_ref().is_some_and(|s| s.recording_active) {
                750
            } else {
                1_000
            };
            if self.last_poll.elapsed() >= Duration::from_millis(status_poll_ms) {
                self.last_poll = std::time::Instant::now();
                self.refresh_status();
            }
            let exports_poll_ms = if self.active_tab == UiTab::Exports {
                750
            } else {
                2_500
            };
            if self.last_exports_poll.elapsed() >= Duration::from_millis(exports_poll_ms) {
                self.last_exports_poll = std::time::Instant::now();
                self.refresh_exports_list();
            }
        }

        // O daemon restaura o HWND. A própria thread gráfica também solicita
        // foco uma vez por reabertura, inclusive via bandeja ou atalho.
        if let Some(status) = &self.status {
            let request = status.ui_open_requests;
            if self
                .last_open_request
                .replace(request)
                .is_some_and(|last| request > last)
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }

        // Sobe até 8 miniaturas já decodificadas fora da thread da UI para texturas GPU (LRU <= 128).
        let uploaded = self.preview_mgr.pump_decoded_into_egui(
            ctx,
            8,
            self.lifecycle.are_repaints_suspended(),
        );
        let (played_ms, video_uploaded) = self
            .video_preview
            .tick_and_upload(ctx, self.lifecycle.are_repaints_suspended());
        if let Some(ms) = played_ms {
            self.timeline.playhead_ms = ms;
        }
        if uploaded > 0 || video_uploaded {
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
                    "Retomar captura"
                };
                if ui.button(toggle_text).clicked() {
                    if let Ok(IpcResponsePayload::RecordingToggled { recording_active }) =
                        self.send_command(IpcCommand::ToggleRecording)
                    {
                        self.feedback = if recording_active {
                            "Captura retomada no daemon.".to_string()
                        } else {
                            "Captura pausada manualmente no daemon.".to_string()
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
                        let state_lbl = if let Some(det) = &status.detection_status {
                            det.clone()
                        } else {
                            match status.active_session_state.as_deref() {
                                Some("recording") => "Gravando".into(),
                                Some("candidate") => "Confirmando janela".into(),
                                Some("paused") => "Captura pausada".into(),
                                Some("fault") => "Falha de captura".into(),
                                _ if status.recording_active => "Aguardando jogo".into(),
                                _ => "Captura pausada manualmente".into(),
                            }
                        };
                        let state_color = if !status.recording_active {
                            egui::Color32::from_gray(180)
                        } else if status.active_session_state.as_deref() == Some("fault") {
                            egui::Color32::from_rgb(230, 85, 85)
                        } else if status.pending_suggested_game.is_some()
                            || status.active_session_state.as_deref() == Some("paused")
                        {
                            egui::Color32::from_rgb(235, 190, 65)
                        } else {
                            egui::Color32::from_rgb(90, 215, 130)
                        };
                        ui.colored_label(state_color, state_lbl);
                        if let Some(game) = &status.active_game_name {
                            ui.separator();
                            ui.small(format!("Jogo: {game}"));
                        }
                    } else {
                        ui.colored_label(egui::Color32::from_rgb(230, 120, 90), &self.feedback);
                    }
                    if self.client.is_none() {
                        ui.separator();
                        ui.colored_label(
                            egui::Color32::from_rgb(235, 190, 65),
                            "Reconectando ao daemon em segundo plano...",
                        );
                    }
                });

                let mut suggested_resolution: Option<(String, String, SuggestedGameAction)> = None;
                if let Some(status) = &self.status {
                    if let Some(suggested) = &status.pending_suggested_game {
                        ui.add_space(4.0);
                        egui::Frame::group(ui.style())
                            .fill(egui::Color32::from_rgba_unmultiplied(45, 135, 200, 32))
                            .stroke(egui::Stroke::new(
                                1.0_f32,
                                egui::Color32::from_rgb(75, 165, 225),
                            ))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(130, 210, 255),
                                        format!(
                                            "Jogo detectado em tela cheia: {} ({})",
                                            suggested.display_name,
                                            crate::detect::exe_basename(&suggested.exe_key)
                                        ),
                                    );
                                    if ui
                                        .add(
                                            egui::Button::new("Autorizar e gravar")
                                                .fill(egui::Color32::from_rgb(42, 145, 95)),
                                        )
                                        .clicked()
                                    {
                                        suggested_resolution = Some((
                                            suggested.exe_key.clone(),
                                            suggested.display_name.clone(),
                                            SuggestedGameAction::AllowAndRecord,
                                        ));
                                    }
                                    if ui.button("Bloquear").clicked() {
                                        suggested_resolution = Some((
                                            suggested.exe_key.clone(),
                                            suggested.display_name.clone(),
                                            SuggestedGameAction::Block,
                                        ));
                                    }
                                    if ui.button("Ignorar").clicked() {
                                        suggested_resolution = Some((
                                            suggested.exe_key.clone(),
                                            suggested.display_name.clone(),
                                            SuggestedGameAction::Ignore,
                                        ));
                                    }
                                });
                            });
                    }
                    if status.wgc_yellow_border_mandatory {
                        ui.colored_label(
                            egui::Color32::from_rgb(235, 190, 55),
                            "[!] Windows 10: a borda amarela do WGC é obrigatória na janela capturada.",
                        );
                    }
                    if status.process_loopback_reduced {
                        let reason = status
                            .process_loopback_reason
                            .as_deref()
                            .unwrap_or("Application Loopback por PID indisponível (requer Windows 11 / build >= 20348).");
                        ui.colored_label(
                            egui::Color32::from_rgb(235, 175, 55),
                            format!("[!] Modo reduzido (vídeo + microfone): {reason}"),
                        );
                    }
                    if let Some(diagnostic) = &status.capture_diagnostic {
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 85, 85),
                            format!("Diagnóstico de captura: {diagnostic}"),
                        );
                    }
                }
                if let Some((exe_key, display_name, action)) = suggested_resolution {
                    match self.send_command(IpcCommand::ResolveSuggestedGame {
                        exe_key,
                        display_name: display_name.clone(),
                        action,
                    }) {
                        Ok(IpcResponsePayload::ConfigUpdated { config }) => {
                            if !self.settings.dirty {
                                let shortcuts = self.settings.shortcuts.clone();
                                let games = self.settings.known_games.clone();
                                let managed = self.settings.managed_bytes;
                                let free = self.settings.free_volume_bytes;
                                self.settings = SettingsDraft::from_config(
                                    config, shortcuts, games, managed, free,
                                );
                            }
                            self.feedback = match action {
                                SuggestedGameAction::AllowAndRecord => {
                                    format!("{display_name} autorizado na allowlist.")
                                }
                                SuggestedGameAction::Block => {
                                    format!("{display_name} adicionado à blocklist.")
                                }
                                SuggestedGameAction::Ignore => {
                                    format!("Sugestão de {display_name} ignorada.")
                                }
                            };
                            self.refresh_status();
                        }
                        Ok(IpcResponsePayload::Error(err)) => {
                            self.feedback = format!("Erro ao processar sugestão: {err}");
                        }
                        Err(err) => {
                            self.feedback = format!("Erro IPC: {err}");
                        }
                        _ => {}
                    }
                }
            });

            ui.add_space(6.0);

            if self.active_tab != self.prev_tab {
                if self.prev_tab == UiTab::Settings {
                    self.stop_mic_test();
                }
                if self.prev_tab == UiTab::Timeline {
                    // Libera decoder MFT + cache de índices ao sair da aba Timeline (mantém miniatura/quadro estático).
                    self.video_preview.release_decoder();
                    self.cancel_timeline_plan_if_any();
                }
                if self.active_tab == UiTab::Timeline {
                    if self.timeline.entries.is_empty() {
                        self.reload_timeline_window();
                    } else if self.timeline_needs_refresh {
                        self.refresh_timeline_incremental();
                    }
                } else if self.active_tab == UiTab::Exports {
                    self.refresh_exports_list();
                }
                self.prev_tab = self.active_tab;
            }
            self.poll_mic_test();

            match self.active_tab {
                UiTab::Timeline => {
                    // Atalhos rápidos estilo editor (quando nenhum campo de texto tem foco):
                    // Espaço = Play/Pause · C = Selecionar clipe (30 s) · [ / ] = Início / Fim aqui.
                    if !ctx.wants_keyboard_input() {
                        let (press_space, press_c, press_open, press_close) = ctx.input(|i| {
                            (
                                i.key_pressed(egui::Key::Space),
                                i.key_pressed(egui::Key::C)
                                    && !i.modifiers.ctrl
                                    && !i.modifiers.alt
                                    && !i.modifiers.command,
                                i.key_pressed(egui::Key::OpenBracket),
                                i.key_pressed(egui::Key::CloseBracket),
                            )
                        });
                        if press_space {
                            self.toggle_video_playback();
                        } else if press_c {
                            self.select_clip_around_playhead();
                        } else if press_open {
                            self.set_trim_in_at_playhead();
                        } else if press_close {
                            self.set_trim_out_at_playhead();
                        }
                    }

                    let viewport_w = ui.available_width();
                    if self.video_preview.is_playing() {
                        self.timeline.ensure_playhead_visible(viewport_w);
                    }
                    self.prefetch_visible_thumbnails(viewport_w);

                    // 1) Player de vídeo 16:9 centralizado e adaptativo no topo.
                    let selected_game_name = self.timeline.selected_session_id.and_then(|sid| {
                        self.timeline
                            .session_entries(sid)
                            .first()
                            .map(|e| e.game_display_name.clone())
                    });
                    let player_max_h = (ui.available_height() - 215.0_f32).clamp(200.0_f32, 460.0_f32);
                    if let Some(VideoViewportAction::TogglePlayPause) =
                        self.video_preview.render_viewport(
                            ui,
                            self.timeline.selected_session_id,
                            selected_game_name.as_deref(),
                            self.timeline.playhead_ms,
                            &self.timeline.thumbnails,
                            &mut self.preview_mgr,
                            player_max_h,
                        )
                    {
                        self.toggle_video_playback();
                    }

                    ui.add_space(6.0_f32);

                    // 2) Faixa interativa da linha do tempo (miniaturas + régua + alças In/Out + playhead).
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
                                self.select_timeline_session(session_id, game_name);
                            }
                            TimelineUiEvent::SelectionChanged {
                                session_id,
                                game_name,
                                in_ms,
                                out_ms,
                                drag_finished: _,
                            } => {
                                if self.video_preview.is_playing() {
                                    self.video_preview.pause();
                                }
                                let mut disp = PipeDispatcher {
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
                                self.update_local_export_estimate();
                            }
                            TimelineUiEvent::PlayheadScrubbed {
                                session_id,
                                playhead_ms,
                                drag_finished: _,
                            } => {
                                if self.video_preview.is_playing() {
                                    self.video_preview.pause();
                                }
                                self.video_preview.request_seek(session_id, playhead_ms);
                            }
                        }
                    }

                    ui.add_space(6.0_f32);

                    // 3) Barra de transporte estilo Steam + Exportar Clipe em um clique.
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
                    let sessions = self.timeline.distinct_sessions();
                    let session_duration_ms = self
                        .timeline
                        .selected_session_id
                        .and_then(|sid| self.timeline.session_bounds_ms(sid))
                        .map(|(_, max_ms)| max_ms)
                        .unwrap_or(0);

                    if let Some(exp_action) = render_steam_transport_and_export_bar(
                        ui,
                        &mut self.export_ctrl,
                        &sessions,
                        self.timeline.selected_session_id,
                        self.timeline.playhead_ms,
                        session_duration_ms,
                        self.video_preview.is_playing(),
                        drive_compiled,
                        pause_analysis.run_count,
                        pause_analysis.compacted_pause_ms,
                        pause_analysis.requires_split_fallback,
                    ) {
                        match exp_action {
                            ExportUiAction::SelectSession {
                                session_id,
                                game_name,
                            } => {
                                self.select_timeline_session(session_id, game_name);
                            }
                            ExportUiAction::ReloadTimeline => self.reload_timeline_window(),
                            ExportUiAction::TogglePlayPause => self.toggle_video_playback(),
                            ExportUiAction::SeekRelativeMs(delta_ms) => {
                                let next = if delta_ms >= 0 {
                                    self.timeline
                                        .playhead_ms
                                        .saturating_add(delta_ms as u64)
                                } else {
                                    self.timeline
                                        .playhead_ms
                                        .saturating_sub(delta_ms.unsigned_abs())
                                };
                                self.seek_playhead_to(next);
                            }
                            ExportUiAction::SelectClipAroundPlayhead => {
                                self.select_clip_around_playhead();
                            }
                            ExportUiAction::FocusOnTrim => {
                                if self.export_ctrl.has_valid_selection() {
                                    if let Some(sid) = self.timeline.selected_session_id {
                                        self.timeline.mark_user_interacted(sid);
                                    }
                                    let vw = self.timeline.last_viewport_width_px;
                                    self.timeline.focus_range(
                                        self.export_ctrl.requested_in_ms,
                                        self.export_ctrl.requested_out_ms,
                                        vw,
                                    );
                                }
                            }
                            ExportUiAction::SetInAtPlayhead => {
                                self.set_trim_in_at_playhead();
                            }
                            ExportUiAction::SetOutAtPlayhead => {
                                self.set_trim_out_at_playhead();
                            }
                            ExportUiAction::ClearTrim => {
                                let mut disp = PipeDispatcher {
                                    client: &mut self.client,
                                };
                                let _ = self
                                    .export_ctrl
                                    .clear_selection(&mut disp, &mut self.lifecycle);
                            }
                            ExportUiAction::SelectMode(mode) => {
                                if self.export_ctrl.selected_mode != mode {
                                    self.cancel_timeline_plan_if_any();
                                    self.export_ctrl.selected_mode = mode;
                                }
                            }
                            ExportUiAction::ExportPrimary => {
                                self.execute_primary_export();
                            }
                            ExportUiAction::PlanPreview(mode) => {
                                self.export_ctrl.selected_mode = mode;
                            }
                            ExportUiAction::SplitButton(split_action) => {
                                self.video_preview.pause();
                                if self.export_ctrl.multi_run_strategy
                                    == crate::media::MultiRunStrategy::CompactWithElst
                                {
                                    self.export_ctrl.multi_run_confirmed = true;
                                }
                                let out_path = self.build_output_path(split_action.export_mode());
                                let mut disp = PipeDispatcher {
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
                                self.execute_primary_export();
                            }
                            ExportUiAction::CancelActivePlan => {
                                self.cancel_timeline_plan_if_any();
                                self.refresh_status();
                            }
                            ExportUiAction::SwitchStrategy(strategy) => {
                                let mut disp = PipeDispatcher {
                                    client: &mut self.client,
                                };
                                let _ = self.export_ctrl.set_multi_run_strategy(
                                    &mut disp,
                                    &mut self.lifecycle,
                                    strategy,
                                );
                            }
                            ExportUiAction::CancelExportJob(_)
                            | ExportUiAction::RefreshExports
                            | ExportUiAction::RevealInExplorer(_) => {}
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
                            ExportUiAction::RevealInExplorer(path) => {
                                self.reveal_in_explorer(&path);
                            }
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

                    let dialog_open = self.dialogs.is_open();
                    if let Some(set_action) = render_settings_panel(
                        ui,
                        &mut self.settings,
                        &self.mic_test,
                        discord_compiled,
                        drive_compiled,
                        dialog_open,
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
                                        let new_rev = config.revision;
                                        let shortcuts = self.settings.shortcuts.clone();
                                        let games = self.settings.known_games.clone();
                                        let managed = self.settings.managed_bytes;
                                        let free = self.settings.free_volume_bytes;
                                        self.settings = SettingsDraft::from_config(
                                            config, shortcuts, games, managed, free,
                                        );
                                        self.settings.set_feedback(
                                            format!("Configurações salvas no daemon (rev {new_rev})."),
                                            false,
                                        );
                                        self.timeline_needs_refresh = true;
                                        self.refresh_status();
                                        self.refresh_config(false);
                                    }
                                    Ok(IpcResponsePayload::Error(err)) => {
                                        self.settings.set_feedback(
                                            format!("Erro ao salvar: {}", err.message),
                                            true,
                                        );
                                    }
                                    Err(err) => {
                                        self.settings.set_feedback(
                                            format!("Erro IPC ao salvar: {err}"),
                                            true,
                                        );
                                    }
                                    Ok(other) => {
                                        self.settings.set_feedback(
                                            format!("Resposta inesperada ao salvar: {other:?}"),
                                            true,
                                        );
                                    }
                                }
                            }
                            SettingsUiAction::ReloadConfig => self.refresh_config(true),
                            SettingsUiAction::PickFolder(target) => {
                                let (title, current_text) = match target {
                                    DialogTarget::BufferRoot => (
                                        "Selecionar pasta do buffer do Izanagi",
                                        self.settings.buffer_root_text.trim(),
                                    ),
                                    DialogTarget::ExportRoot => (
                                        "Selecionar pasta de exports do Izanagi",
                                        self.settings.export_root_text.trim(),
                                    ),
                                    _ => ("Selecionar pasta", ""),
                                };
                                let initial_dir = (!current_text.is_empty())
                                    .then(|| PathBuf::from(current_text));
                                self.dialogs.launch(
                                    DialogRequest::PickFolder {
                                        target,
                                        title: title.to_string(),
                                        initial_dir,
                                    },
                                    ctx,
                                );
                            }
                            SettingsUiAction::PickExecutables(target) => {
                                let title = match target {
                                    DialogTarget::Allowlist => {
                                        "Adicionar executáveis (.exe) à Allowlist"
                                    }
                                    DialogTarget::Blocklist => {
                                        "Adicionar executáveis (.exe) à Blocklist"
                                    }
                                    _ => "Selecionar executáveis (.exe)",
                                };
                                self.dialogs.launch(
                                    DialogRequest::PickExecutables {
                                        target,
                                        title: title.to_string(),
                                        initial_dir: None,
                                    },
                                    ctx,
                                );
                            }
                            SettingsUiAction::TestOptionalService(service) => {
                                match self.send_command(IpcCommand::Connect { service }) {
                                    Ok(IpcResponsePayload::Error(err)) => {
                                        self.settings.set_feedback(
                                            format!("Fronteira IPC: {}", err.message),
                                            true,
                                        );
                                    }
                                    Ok(other) => {
                                        self.settings
                                            .set_feedback(format!("Resposta: {other:?}"), false);
                                    }
                                    Err(err) => {
                                        self.settings
                                            .set_feedback(format!("Erro IPC: {err}"), true);
                                    }
                                }
                            }
                            SettingsUiAction::ToggleMicTest(enable) => {
                                if enable {
                                    self.mic_test.active = true;
                                    self.mic_test.error = None;
                                    self.mic_test.meter.reset();
                                    self.last_mic_poll = std::time::Instant::now()
                                        .checked_sub(Duration::from_millis(60))
                                        .unwrap_or_else(std::time::Instant::now);
                                    self.poll_mic_test();
                                } else {
                                    self.stop_mic_test();
                                }
                            }
                        }
                    }
                }
            }
        });

        let viewport_debouncing = self.active_tab == UiTab::Timeline
            && (self.timeline.is_pan_dragging
                || self
                    .timeline
                    .last_viewport_change_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(180)));
        let repaint_ms = if self.active_tab == UiTab::Timeline
            && (self.video_preview.is_playing() || self.video_preview.decoding_pending)
        {
            33
        } else if self.mic_test.active && self.active_tab == UiTab::Settings {
            55
        } else if self.client.is_none() || viewport_debouncing {
            120
        } else {
            1_000
        };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));
    }
}

/// A segunda tentativa continua em DX12 e prefere outro adaptador compatível.
pub fn run_ui(config: UiLaunchConfig) -> Result<(), String> {
    let mut options = build_ui_native_options();
    let icon = crate::icon::rgba(64)?;
    log("Ícone da janela 64x64 pronto");
    options.viewport = options.viewport.with_icon(egui::IconData {
        rgba: icon,
        width: 64,
        height: 64,
    });
    match run_window(config.clone(), options.clone()) {
        Ok(()) => Ok(()),
        Err(e @ eframe::Error::Wgpu(_)) => {
            log(format!(
                "Falha DX12 LowPower: {e}. Repetindo em DX12 HighPerformance"
            ));
            if let WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
                setup.power_preference = PowerPreference::HighPerformance;
            }
            run_window(config, options)
                .map_err(|second| format!("DX12 LowPower: {e}. DX12 HighPerformance: {second}"))
        }
        Err(e) => Err(format!("Falha ao executar interface eframe: {e}")),
    }
}

fn run_window(config: UiLaunchConfig, options: eframe::NativeOptions) -> eframe::Result<()> {
    eframe::run_native(
        "Izanagi",
        options,
        Box::new(move |cc| {
            if let Some(state) = &cc.wgpu_render_state {
                let info = state.adapter.get_info();
                log(format!(
                    "Superfície pronta {:?} {}",
                    info.backend, info.name
                ));
            }
            #[cfg(windows)]
            if config.daemon_pid != 0 {
                use windows::Win32::{Foundation::CloseHandle, System::Threading::*};
                match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, config.daemon_pid) } {
                    Ok(parent) => {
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
                    Err(e) => log(format!("Monitor do daemon indisponível: {e}")),
                }
            }
            Ok(Box::new(IzanagiUiApp::new(config)))
        }),
    )
}
