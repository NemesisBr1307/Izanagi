use crate::ipc::pipe::{NamedPipeClient, PipeError};
use crate::ipc::protocol::{
    DaemonStatusSnapshot, IpcCommand, IpcResponsePayload, OptionalService,
};
use eframe::egui;
use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
use eframe::wgpu::{Backends, InstanceDescriptor, PowerPreference};
use std::time::Duration;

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
            .with_inner_size([1080.0, 680.0])
            .with_min_inner_size([820.0, 520.0]),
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

struct IzanagiUiApp {
    config: UiLaunchConfig,
    client: Option<NamedPipeClient>,
    status: Option<DaemonStatusSnapshot>,
    lifecycle: UiLifecycleState,
    save_last_seconds: u32,
    feedback: String,
    pending_close_command: bool,
}

impl IzanagiUiApp {
    fn new(config: UiLaunchConfig) -> Self {
        let save_last_seconds = config.default_save_last_seconds.max(1);
        let mut app = Self {
            config,
            client: None,
            status: None,
            lifecycle: UiLifecycleState::new(),
            save_last_seconds,
            feedback: "Conectando ao daemon local...".to_string(),
            pending_close_command: false,
        };
        app.ensure_connected();
        app.refresh_status();
        app
    }

    fn ensure_connected(&mut self) {
        if self.client.is_some() {
            return;
        }
        match NamedPipeClient::connect_and_authenticate(
            &self.config.pipe_name,
            &self.config.auth_token,
            Duration::from_secs(2),
        ) {
            Ok(client) => {
                self.client = Some(client);
                self.feedback = "Conectado ao daemon local via Named Pipe.".to_string();
            }
            Err(err) => {
                self.feedback = format!("Daemon indisponível: {err}");
            }
        }
    }

    fn send_command(&mut self, command: IpcCommand) -> Result<IpcResponsePayload, PipeError> {
        self.ensure_connected();
        let Some(client) = self.client.as_mut() else {
            return Err(PipeError::Disconnected);
        };
        match client.send_command(command) {
            Ok(resp) => Ok(resp.payload),
            Err(err) => {
                self.client = None;
                Err(err)
            }
        }
    }

    fn refresh_status(&mut self) {
        match self.send_command(IpcCommand::GetStatus) {
            Ok(IpcResponsePayload::Status(snapshot)) => {
                self.status = Some(snapshot);
            }
            Ok(IpcResponsePayload::Error(err)) => {
                self.feedback = format!("Erro do daemon: {err}");
            }
            Ok(_) => {}
            Err(err) => {
                self.feedback = format!("Falha ao consultar status: {err}");
            }
        }
    }

    fn drain_unconfirmed_plans_over_ipc(&mut self, tracked_ids: &[i64]) -> usize {
        let mut released = 0usize;
        for &export_id in tracked_ids {
            if let Ok(IpcResponsePayload::PlanReleased { deleted: true, .. }) =
                self.send_command(IpcCommand::ReleasePlan { export_id })
            {
                released += 1;
            }
        }
        if let Ok(IpcResponsePayload::AllUnconfirmedPlansReleased { deleted_count }) =
            self.send_command(IpcCommand::ReleaseAllUnconfirmedPlans)
        {
            released = released.max(deleted_count);
        }
        released
    }

    fn trigger_send_to_tray_close(&mut self, ctx: &egui::Context) {
        let tracked = self.lifecycle.tracked_plan_ids().to_vec();
        let released = self.drain_unconfirmed_plans_over_ipc(&tracked);
        let disposition = self.lifecycle.on_close_or_send_to_tray(|_| released);
        match disposition {
            UiCloseDisposition::CancelCloseAndDrainPlans { .. } => {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.pending_close_command = true;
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

        // Enquanto minimizada (WM_SIZE / SIZE_MINIMIZED), mantém `--ui` vivo sem agendar repaints.
        if self.lifecycle.are_repaints_suspended() {
            return;
        }

        egui::TopBottomPanel::top("izanagi_top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Izanagi");
                ui.separator();
                ui.label("Backend gráfico: wgpu DX12 (LowPower)");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Enviar à bandeja").clicked() {
                        self.trigger_send_to_tray_close(ctx);
                    }
                    if ui.button("Atualizar").clicked() {
                        self.refresh_status();
                    }
                });
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(8.0);
            ui.label(&self.feedback);
            ui.add_space(12.0);

            if let Some(status) = &self.status {
                ui.group(|ui| {
                    ui.label(format!("PID do daemon: {}", status.daemon_pid));
                    ui.label(format!(
                        "Gravação ativa: {}",
                        if status.recording_active { "Sim" } else { "Não" }
                    ));
                    ui.label(format!(
                        "Planos de exportação em aberto (planning): {}",
                        status.active_plan_count
                    ));
                    ui.label(format!(
                        "Extensões opcionais compiladas — discord-rpc: {} | drive: {}",
                        status.discord_rpc_compiled, status.drive_compiled
                    ));
                    if status.wgc_yellow_border_mandatory {
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 185, 50),
                            "Windows 10: a borda amarela do WGC é obrigatória na janela capturada.",
                        );
                    }
                    if let Some(diagnostic) = &status.capture_diagnostic {
                        ui.colored_label(
                            egui::Color32::from_rgb(220, 80, 80),
                            format!("Diagnóstico de captura: {diagnostic}"),
                        );
                    }
                });
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let toggle_text = if self.status.as_ref().is_some_and(|s| s.recording_active) {
                    "Pausar gravação"
                } else {
                    "Iniciar gravação"
                };
                if ui.button(toggle_text).clicked() {
                    match self.send_command(IpcCommand::ToggleRecording) {
                        Ok(IpcResponsePayload::RecordingToggled { recording_active }) => {
                            self.feedback = if recording_active {
                                "Gravação iniciada no daemon.".to_string()
                            } else {
                                "Gravação pausada no daemon.".to_string()
                            };
                            self.refresh_status();
                        }
                        Ok(IpcResponsePayload::Error(err)) => {
                            self.feedback = format!("Erro: {err}");
                        }
                        Ok(_) => {}
                        Err(err) => {
                            self.feedback = format!("Erro IPC: {err}");
                        }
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
                        }
                        Ok(IpcResponsePayload::Error(err)) => {
                            self.feedback = format!("Erro: {err}");
                        }
                        Ok(_) => {}
                        Err(err) => {
                            self.feedback = format!("Erro IPC: {err}");
                        }
                    }
                }

                if ui.button("Testar fronteira Discord").clicked() {
                    match self.send_command(IpcCommand::Connect {
                        service: OptionalService::Discord,
                    }) {
                        Ok(IpcResponsePayload::Error(err)) => {
                            self.feedback = format!("Fronteira IPC: {err}");
                        }
                        Ok(other) => {
                            self.feedback = format!("Resposta: {other:?}");
                        }
                        Err(err) => {
                            self.feedback = format!("Erro IPC: {err}");
                        }
                    }
                }
            });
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
        Box::new(move |_cc| Ok(Box::new(IzanagiUiApp::new(config)))),
    )
    .map_err(|err| format!("falha ao executar interface eframe/wgpu DX12: {err}"))
}
