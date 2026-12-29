use crate::ipc::protocol::{
    IpcCommand, IpcEnvelope, IpcErrorCode, IpcResponsePayload, IpcRouter, IpcSessionState,
    OptionalService,
};
use crate::media::MultiRunStrategy;
use crate::store::index::{ExportDbState, ExportMode, ExportOutcomeRecord};
use crate::ui::{UiCloseDisposition, UiLifecycleState};
use eframe::egui;
use std::sync::atomic::{AtomicU64, Ordering};

/// Ação disparada pelo Split Button de exportação da linha do tempo (seção 10 / B9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportSplitAction {
    /// Ação principal: Exportar Clipe (Mixado — vídeo + trilha Mix).
    ExportClipMixed,
    /// Ação secundária: Exportar para Edição (Multifaixa — vídeo + Jogo/Discord/Microfone).
    ExportForEditingMultitrack,
    /// Extensão opcional B13: respeita fronteira `Unsupported` quando `drive` não está compilado.
    ExportAndUploadDrive,
}

impl ExportSplitAction {
    pub const fn label(self) -> &'static str {
        match self {
            Self::ExportClipMixed => "Exportar Clipe (Mixado)",
            Self::ExportForEditingMultitrack => "Exportar para Edição (Multifaixa)",
            Self::ExportAndUploadDrive => "Exportar e Enviar para o Drive",
        }
    }

    pub const fn tracks_summary(self) -> &'static str {
        match self {
            Self::ExportClipMixed => "Vídeo H.264 + 1 trilha AAC (Mix)",
            Self::ExportForEditingMultitrack => "Vídeo H.264 + 3 trilhas AAC (Jogo / Discord / Microfone)",
            Self::ExportAndUploadDrive => "Vídeo H.264 + Mix + Google Drive (extensão B13)",
        }
    }

    pub const fn export_mode(self) -> ExportMode {
        match self {
            Self::ExportClipMixed | Self::ExportAndUploadDrive => ExportMode::Mixed,
            Self::ExportForEditingMultitrack => ExportMode::Editing,
        }
    }
}

/// Abstração de despacho IPC para a máquina de estados de seleção e exportação,
/// permitindo o mesmo código rodar sobre Named Pipe no `--ui` e in-process em testes determinísticos.
pub trait ExportIpcDispatcher {
    fn dispatch(&mut self, command: IpcCommand) -> Result<IpcResponsePayload, String>;
}

/// Adaptador in-process autenticado sobre `IpcRouter` para testes determinísticos sem Named Pipe.
pub struct RouterExportDispatcher<'a> {
    router: &'a IpcRouter,
    session: IpcSessionState,
    next_id: AtomicU64,
}

impl<'a> RouterExportDispatcher<'a> {
    pub fn connect(router: &'a IpcRouter, auth_token: &str) -> Result<Self, String> {
        let mut session = IpcSessionState::new(std::process::id());
        let resp = router.handle_envelope(
            IpcEnvelope {
                id: 1,
                command: IpcCommand::Hello {
                    protocol_version: crate::PROTOCOL_VERSION,
                    auth_token: auth_token.to_string(),
                },
            },
            &mut session,
        );
        match resp.payload {
            IpcResponsePayload::HelloAck { .. } => Ok(Self {
                router,
                session,
                next_id: AtomicU64::new(2),
            }),
            IpcResponsePayload::Error(err) => Err(err.to_string()),
            other => Err(format!("resposta inesperada no Hello: {other:?}")),
        }
    }
}

impl ExportIpcDispatcher for RouterExportDispatcher<'_> {
    fn dispatch(&mut self, command: IpcCommand) -> Result<IpcResponsePayload, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let resp = self
            .router
            .handle_envelope(IpcEnvelope { id, command }, &mut self.session);
        Ok(resp.payload)
    }
}

/// Metadados de um plano `planning` ativo reservado no daemon via `PlanExport`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveExportPlan {
    pub export_id: i64,
    pub plan_id: String,
    pub request_key: String,
    pub session_id: i64,
    pub game_name: String,
    pub mode: ExportMode,
    pub strategy: MultiRunStrategy,
    pub local_path: String,
    pub requested_in_ms: u64,
    pub requested_out_ms: u64,
    pub actual_in_ms: u64,
    pub actual_out_ms: u64,
    pub compacted_pause_ms: u64,
    pub run_count: usize,
    pub estimated_output_bytes: u64,
    pub requires_multi_run_confirmation: bool,
    pub pinned_segment_ids: Vec<i64>,
}

/// Resultado de um despacho do Split Button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitButtonOutcome {
    /// Plano criado e aguardando confirmação explícita do usuário (ex.: pausa compactada).
    AwaitingMultiRunConfirmation(ActiveExportPlan),
    /// Plano confirmado (`planning -> queued`).
    ConfirmedQueued {
        export_id: i64,
        mode: ExportMode,
        strategy: MultiRunStrategy,
    },
    /// Plano confirmado e remux concluído (`local_ready`).
    Completed {
        export_id: i64,
        mode: ExportMode,
        strategy: MultiRunStrategy,
        output_paths: Vec<String>,
        actual_in_ms: u64,
        actual_out_ms: u64,
        encoder_calls: u64,
    },
    /// Ação opcional não suportada na compilação atual (fronteira `Unsupported`).
    UnsupportedFeature {
        feature: String,
        message: String,
    },
}

/// Máquina de estados determinística da seleção In/Out, ajuste imediato ao keyframe IDR,
/// aviso de pausas compactadas, Split Button e drenagem garantida de `ReleasePlan`.
#[derive(Debug, Clone)]
pub struct SelectionExportController {
    pub session_id: Option<i64>,
    pub game_name: String,
    pub requested_in_ms: u64,
    pub requested_out_ms: u64,
    /// Intervalo ajustado ao IDR retornado por `PlanExport` (mostrado visualmente na timeline).
    pub snapped_in_ms: Option<u64>,
    pub snapped_out_ms: Option<u64>,
    pub selected_mode: ExportMode,
    pub multi_run_strategy: MultiRunStrategy,
    /// Confirmação explícita do usuário para compactar pausas deliberadas (`Paused(A)` / múltiplos `run_no`).
    pub multi_run_confirmed: bool,
    pub active_plan: Option<ActiveExportPlan>,
    /// Estimativa rápida em RAM baseada nos segmentos carregados (dispensa `PlanExport` automático).
    pub local_estimated_bytes: Option<u64>,
    pub last_feedback: String,
    pub last_error: Option<String>,
}

impl Default for SelectionExportController {
    fn default() -> Self {
        Self::new()
    }
}

impl SelectionExportController {
    pub fn new() -> Self {
        Self {
            session_id: None,
            game_name: String::new(),
            requested_in_ms: 0,
            requested_out_ms: 0,
            snapped_in_ms: None,
            snapped_out_ms: None,
            selected_mode: ExportMode::Mixed,
            multi_run_strategy: MultiRunStrategy::CompactWithElst,
            multi_run_confirmed: false,
            active_plan: None,
            local_estimated_bytes: None,
            last_feedback: "Navegue pela timeline e clique em 'Selecionar clipe' (C) para marcar um trecho.".to_string(),
            last_error: None,
        }
    }

    pub fn has_valid_selection(&self) -> bool {
        self.session_id.is_some() && self.requested_out_ms > self.requested_in_ms
    }

    pub fn active_plan(&self) -> Option<&ActiveExportPlan> {
        self.active_plan.as_ref()
    }

    /// Quantidade de pré-roll (em ms) adicionada à esquerda ao ajustar ao keyframe IDR anterior.
    pub fn idr_preroll_ms(&self) -> u64 {
        match self.snapped_in_ms {
            Some(actual_in) => self.requested_in_ms.saturating_sub(actual_in),
            None => 0,
        }
    }

    /// Indica se o plano atual cruza pausas deliberadas (`Paused(A)` / múltiplos `run_no`).
    pub fn has_compacted_pauses(&self) -> bool {
        self.active_plan
            .as_ref()
            .is_some_and(|p| p.run_count > 1 || p.compacted_pause_ms > 0)
    }

    /// Atualiza a seleção In/Out. Se houver um plano `planning` ativo e o intervalo/sessão mudou,
    /// drena imediatamente `ReleasePlan` no daemon para liberar pins e `UNIQUE(local_path)`.
    pub fn update_selection<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
        session_id: i64,
        game_name: impl Into<String>,
        in_ms: u64,
        out_ms: u64,
    ) -> usize {
        let game_name = game_name.into();
        let changed = self.session_id != Some(session_id)
            || self.requested_in_ms != in_ms
            || self.requested_out_ms != out_ms;

        let released = if changed && self.active_plan.is_some() {
            self.cancel_active_plan(dispatcher, lifecycle)
        } else {
            0
        };

        self.session_id = Some(session_id);
        self.game_name = game_name;
        self.requested_in_ms = in_ms;
        self.requested_out_ms = out_ms;
        if changed {
            self.snapped_in_ms = None;
            self.snapped_out_ms = None;
            self.local_estimated_bytes = None;
            self.multi_run_confirmed = false;
            self.last_error = None;
        }
        released
    }

    /// Associa a sessão ativa sem pré-travar um intervalo de corte (a sessão abre livre no final).
    pub fn set_session_without_trim<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
        session_id: i64,
        game_name: impl Into<String>,
    ) -> usize {
        let released = if self.active_plan.is_some() {
            self.cancel_active_plan(dispatcher, lifecycle)
        } else {
            0
        };
        self.session_id = Some(session_id);
        self.game_name = game_name.into();
        self.requested_in_ms = 0;
        self.requested_out_ms = 0;
        self.snapped_in_ms = None;
        self.snapped_out_ms = None;
        self.local_estimated_bytes = None;
        self.multi_run_confirmed = false;
        self.last_error = None;
        self.last_feedback =
            "Navegue pela timeline e clique em 'Selecionar clipe' (C) para marcar um trecho."
                .to_string();
        released
    }

    /// Remove a seleção de corte atual mantendo a sessão selecionada (e libera eventual plano ativo).
    pub fn clear_selection<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
    ) -> usize {
        let released = if self.active_plan.is_some() {
            self.cancel_active_plan(dispatcher, lifecycle)
        } else {
            0
        };
        self.requested_in_ms = 0;
        self.requested_out_ms = 0;
        self.snapped_in_ms = None;
        self.snapped_out_ms = None;
        self.local_estimated_bytes = None;
        self.multi_run_confirmed = false;
        self.last_error = None;
        self.last_feedback =
            "Corte removido. Clique em 'Selecionar clipe' (C) para marcar um novo trecho."
                .to_string();
        released
    }

    /// Altera a estratégia multi-trecho (`CompactWithElst` vs fallback `SplitByRunNo`),
    /// liberando eventual plano anterior para replanejamento consistente.
    pub fn set_multi_run_strategy<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
        strategy: MultiRunStrategy,
    ) -> usize {
        if self.multi_run_strategy == strategy {
            return 0;
        }
        let released = self.cancel_active_plan(dispatcher, lifecycle);
        self.multi_run_strategy = strategy;
        if strategy == MultiRunStrategy::SplitByRunNo {
            self.multi_run_confirmed = true;
        }
        released
    }

    /// Executa `PlanExport` no daemon, atualizando imediatamente `snapped_in_ms`/`snapped_out_ms`
    /// para o keyframe IDR retornado e sinalizando pausas compactadas quando `run_count > 1`.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_current_selection<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
        local_path: String,
        mode: ExportMode,
        strategy: MultiRunStrategy,
        explicit_request_key: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<ActiveExportPlan, String> {
        let Some(session_id) = self.session_id else {
            let msg = "Nenhuma sessão selecionada na linha do tempo.".to_string();
            self.last_error = Some(msg.clone());
            return Err(msg);
        };
        if self.requested_out_ms <= self.requested_in_ms {
            let msg = "Seleção In/Out inválida (Out deve ser maior que In).".to_string();
            self.last_error = Some(msg.clone());
            return Err(msg);
        }

        // Garante no máximo um plano vivo por UI: libera plano anterior antes de replanejar.
        if self.active_plan.is_some() {
            let _ = self.cancel_active_plan(dispatcher, lifecycle);
        }

        self.selected_mode = mode;
        self.multi_run_strategy = strategy;

        let resp = dispatcher.dispatch(IpcCommand::PlanExport {
            session_id,
            game_name: self.game_name.clone(),
            in_ms: self.requested_in_ms,
            out_ms: self.requested_out_ms,
            mode,
            local_path: local_path.clone(),
            strategy,
            request_key: explicit_request_key,
            ttl_ms,
        })?;

        match resp {
            IpcResponsePayload::ExportPlanned {
                export_id,
                plan_id,
                request_key,
                requested_in_ms,
                requested_out_ms,
                actual_in_ms,
                actual_out_ms,
                compacted_pause_ms,
                run_count,
                pinned_segment_ids,
                estimated_output_bytes,
                requires_multi_run_confirmation,
            } => {
                // Ajuste visual imediato ao keyframe IDR retornado por PlanExport.
                self.snapped_in_ms = Some(actual_in_ms);
                self.snapped_out_ms = Some(actual_out_ms);
                lifecycle.track_plan(export_id);

                let plan = ActiveExportPlan {
                    export_id,
                    plan_id,
                    request_key,
                    session_id,
                    game_name: self.game_name.clone(),
                    mode,
                    strategy,
                    local_path,
                    requested_in_ms,
                    requested_out_ms,
                    actual_in_ms,
                    actual_out_ms,
                    compacted_pause_ms,
                    run_count,
                    estimated_output_bytes,
                    requires_multi_run_confirmation,
                    pinned_segment_ids,
                };

                self.last_error = None;
                self.last_feedback = if requires_multi_run_confirmation {
                    format!(
                        "Plano #{export_id} pronto (IDR: {}..{}). Atenção: cruza {} trechos com {} ms de pausas compactadas.",
                        format_ms_short(actual_in_ms),
                        format_ms_short(actual_out_ms),
                        run_count,
                        compacted_pause_ms
                    )
                } else {
                    format!(
                        "Plano #{export_id} pronto (ajustado ao IDR {}..{}, ~{:.2} MB).",
                        format_ms_short(actual_in_ms),
                        format_ms_short(actual_out_ms),
                        estimated_output_bytes as f64 / 1_000_000.0
                    )
                };
                self.active_plan = Some(plan.clone());
                Ok(plan)
            }
            IpcResponsePayload::Error(err) => {
                let msg = format!("Falha ao planejar exportação: {err}");
                self.last_error = Some(msg.clone());
                Err(msg)
            }
            other => {
                let msg = format!("Resposta inesperada em PlanExport: {other:?}");
                self.last_error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Cancela o plano `planning` ativo enviando `ReleasePlan` via IPC e removendo o rastreamento.
    pub fn cancel_active_plan<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
    ) -> usize {
        let Some(plan) = self.active_plan.take() else {
            return 0;
        };
        lifecycle.untrack_plan(plan.export_id);
        let released = match dispatcher.dispatch(IpcCommand::ReleasePlan {
            export_id: plan.export_id,
        }) {
            Ok(IpcResponsePayload::PlanReleased { deleted: true, .. }) => 1,
            _ => 0,
        };
        self.snapped_in_ms = None;
        self.snapped_out_ms = None;
        self.multi_run_confirmed = false;
        self.last_feedback = format!("Plano #{} liberado (ReleasePlan).", plan.export_id);
        released
    }

    /// Confirma o plano ativo via `ConfirmExportPlan` (e opcionalmente executa o remux).
    pub fn confirm_active_plan<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
        execute_immediately: bool,
    ) -> Result<SplitButtonOutcome, String> {
        let Some(plan) = self.active_plan.clone() else {
            let msg = "Nenhum plano de exportação ativo para confirmar.".to_string();
            self.last_error = Some(msg.clone());
            return Err(msg);
        };

        if plan.requires_multi_run_confirmation
            && plan.strategy == MultiRunStrategy::CompactWithElst
            && !self.multi_run_confirmed
        {
            let msg = format!(
                "A seleção cruza {} trechos com {} ms de pausas deliberadas: confirme a compactação ou selecione o fallback dividido por run_no.",
                plan.run_count, plan.compacted_pause_ms
            );
            self.last_error = Some(msg.clone());
            return Err(msg);
        }

        let confirm_resp = dispatcher.dispatch(IpcCommand::ConfirmExportPlan {
            plan_id: plan.plan_id.clone(),
            request_key: plan.request_key.clone(),
            upload: false,
        })?;

        let export_id = match confirm_resp {
            IpcResponsePayload::ExportPlanConfirmed { export_id, .. } => export_id,
            IpcResponsePayload::Error(err) => {
                if err.code == IpcErrorCode::Expired {
                    lifecycle.untrack_plan(plan.export_id);
                    self.active_plan = None;
                }
                let msg = format!("Erro ao confirmar plano: {err}");
                self.last_error = Some(msg.clone());
                return Err(msg);
            }
            other => {
                let msg = format!("Resposta inesperada em ConfirmExportPlan: {other:?}");
                self.last_error = Some(msg.clone());
                return Err(msg);
            }
        };

        lifecycle.untrack_plan(plan.export_id);
        self.active_plan = None;
        self.last_error = None;

        if !execute_immediately {
            self.last_feedback = format!("Exportação #{export_id} confirmada na fila (queued).");
            return Ok(SplitButtonOutcome::ConfirmedQueued {
                export_id,
                mode: plan.mode,
                strategy: plan.strategy,
            });
        }

        match dispatcher.dispatch(IpcCommand::ExecuteExport {
            export_id,
            strategy: plan.strategy,
        })? {
            IpcResponsePayload::ExportCompleted {
                export_id,
                output_paths,
                actual_in_ms,
                actual_out_ms,
                encoder_calls,
                ..
            } => {
                self.last_feedback = format!(
                    "Exportação #{export_id} concluída ({} arquivo(s), zero re-encode).",
                    output_paths.len()
                );
                Ok(SplitButtonOutcome::Completed {
                    export_id,
                    mode: plan.mode,
                    strategy: plan.strategy,
                    output_paths,
                    actual_in_ms,
                    actual_out_ms,
                    encoder_calls,
                })
            }
            IpcResponsePayload::Error(err) => {
                let msg = format!("Falha no remux da exportação #{export_id}: {err}");
                self.last_error = Some(msg.clone());
                Err(msg)
            }
            other => {
                let msg = format!("Resposta inesperada em ExecuteExport: {other:?}");
                self.last_error = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Despacha uma das ações do Split Button:
    /// - `ExportClipMixed`: Vídeo + trilha Mix (`ExportMode::Mixed`)
    /// - `ExportForEditingMultitrack`: Vídeo + Jogo/Discord/Microfone (`ExportMode::Editing`)
    /// - `ExportAndUploadDrive`: respeita fronteira `Unsupported` sem quebrar a UI.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_split_button<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
        action: ExportSplitAction,
        local_path: String,
        explicit_request_key: Option<String>,
        execute_immediately: bool,
    ) -> Result<SplitButtonOutcome, String> {
        if action == ExportSplitAction::ExportAndUploadDrive {
            let resp = dispatcher.dispatch(IpcCommand::Connect {
                service: OptionalService::GoogleDrive,
            })?;
            return match resp {
                IpcResponsePayload::Error(err) if err.code == IpcErrorCode::Unsupported => {
                    let feature = err.feature.unwrap_or_else(|| "drive".to_string());
                    self.last_feedback = format!("Extensão `{feature}` indisponível no MVP: {}", err.message);
                    self.last_error = None;
                    Ok(SplitButtonOutcome::UnsupportedFeature {
                        feature,
                        message: err.message,
                    })
                }
                IpcResponsePayload::Error(err) => Err(err.to_string()),
                _ => Ok(SplitButtonOutcome::UnsupportedFeature {
                    feature: "drive".to_string(),
                    message: "Envio ao Google Drive será concluído em B12-B13.".to_string(),
                }),
            };
        }

        let target_mode = action.export_mode();
        let target_strategy = self.multi_run_strategy;

        let reuse_existing = self.active_plan.as_ref().is_some_and(|p| {
            Some(p.session_id) == self.session_id
                && p.requested_in_ms == self.requested_in_ms
                && p.requested_out_ms == self.requested_out_ms
                && p.mode == target_mode
                && p.strategy == target_strategy
        });

        let plan = if reuse_existing {
            self.active_plan.clone().unwrap()
        } else {
            self.plan_current_selection(
                dispatcher,
                lifecycle,
                local_path,
                target_mode,
                target_strategy,
                explicit_request_key,
                None,
            )?
        };

        if plan.requires_multi_run_confirmation
            && plan.strategy == MultiRunStrategy::CompactWithElst
            && !self.multi_run_confirmed
        {
            return Ok(SplitButtonOutcome::AwaitingMultiRunConfirmation(plan));
        }

        self.confirm_active_plan(dispatcher, lifecycle, execute_immediately)
    }

    /// Drenagem garantida de `ReleasePlan` no fechamento da janela (`WM_CLOSE` / "Enviar à bandeja").
    pub fn on_window_closing<D: ExportIpcDispatcher>(
        &mut self,
        dispatcher: &mut D,
        lifecycle: &mut UiLifecycleState,
    ) -> UiCloseDisposition {
        let mut released_here = 0usize;
        if let Some(plan) = self.active_plan.take() {
            if let Ok(IpcResponsePayload::PlanReleased { deleted: true, .. }) =
                dispatcher.dispatch(IpcCommand::ReleasePlan {
                    export_id: plan.export_id,
                })
            {
                released_here += 1;
            }
        }

        lifecycle.on_close_or_send_to_tray(|tracked| {
            let mut released = released_here;
            for &export_id in tracked {
                if let Ok(IpcResponsePayload::PlanReleased { deleted: true, .. }) =
                    dispatcher.dispatch(IpcCommand::ReleasePlan { export_id })
                {
                    released += 1;
                }
            }
            if let Ok(IpcResponsePayload::AllUnconfirmedPlansReleased { deleted_count }) =
                dispatcher.dispatch(IpcCommand::ReleaseAllUnconfirmedPlans)
            {
                released = released.max(deleted_count);
            }
            released
        })
    }
}

/// Comandos emitidos pelos widgets de transporte e exportação para o loop principal do `IzanagiUiApp`.
#[derive(Debug, Clone)]
pub enum ExportUiAction {
    PlanPreview(ExportMode),
    SplitButton(ExportSplitAction),
    ConfirmActivePlan,
    CancelActivePlan,
    SwitchStrategy(MultiRunStrategy),
    SelectMode(ExportMode),
    ExportPrimary,
    ClearTrim,
    SelectClipAroundPlayhead,
    FocusOnTrim,
    TogglePlayPause,
    SeekRelativeMs(i64),
    SetInAtPlayhead,
    SetOutAtPlayhead,
    SelectSession { session_id: i64, game_name: String },
    ReloadTimeline,
    CancelExportJob(i64),
    RefreshExports,
    RevealInExplorer(String),
}

/// Barra de transporte e exportação no estilo Steam Game Recording:
/// - Esquerda: seletor compacto de sessão + posição atual / duração legíveis (`00:10.2 / 00:30.0`).
/// - Centro: `-10s`, `Play / Pause` (com atalho Espaço), `+10s`, mais botões discretos `Início aqui` / `Fim aqui`.
/// - Direita: seletor compacto de modo (`Mixado` / `Para Edição`), botão principal `Exportar Clipe` e `Limpar corte`.
/// - Abaixo: resumo humano único (`Corte: 01:51 -> 02:53 (1m02s) · ~62,7 MB`) com nota discreta de pré-roll IDR.
#[allow(clippy::too_many_arguments)]
pub fn render_steam_transport_and_export_bar(
    ui: &mut egui::Ui,
    controller: &mut SelectionExportController,
    sessions: &[(i64, String, u32, usize)],
    selected_session_id: Option<i64>,
    playhead_ms: u64,
    session_duration_ms: u64,
    is_playing: bool,
    drive_compiled: bool,
    pause_hint_runs: usize,
    pause_hint_ms: u64,
    pause_requires_split: bool,
) -> Option<ExportUiAction> {
    let mut action = None;

    egui::Frame::group(ui.style())
        .fill(egui::Color32::from_rgb(20, 24, 34))
        .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(44, 52, 68)))
        .show(ui, |ui| {
            // Linha principal estilo Steam: Esquerda (Sessão + Relógio) | Centro (Transporte) | Direita (Modo + Exportar).
            ui.horizontal_wrapped(|ui| {
                // --- ESQUERDA: seletor compacto de sessão + posição / duração legíveis ---
                if !sessions.is_empty() {
                    let current_label = selected_session_id
                        .and_then(|sid| {
                            sessions
                                .iter()
                                .find(|(id, _, _, _)| *id == sid)
                                .map(|(id, name, _, _)| format!("#{id} {name}"))
                        })
                        .unwrap_or_else(|| "Sessão".to_string());

                    egui::ComboBox::from_id_salt("izanagi_session_selector")
                        .selected_text(current_label)
                        .width(155.0_f32)
                        .show_ui(ui, |ui| {
                            for (sid, name, color_rgb, count) in sessions {
                                let selected = selected_session_id == Some(*sid);
                                let dot_color = crate::ui::timeline::color32_from_rgb(*color_rgb);
                                let label = egui::RichText::new(format!(
                                    "#{sid} {name} ({count} seg)"
                                ))
                                .color(if selected {
                                    egui::Color32::WHITE
                                } else {
                                    dot_color
                                });
                                if ui.selectable_label(selected, label).clicked() && !selected {
                                    action = Some(ExportUiAction::SelectSession {
                                        session_id: *sid,
                                        game_name: name.clone(),
                                    });
                                }
                            }
                        });
                } else if ui.small_button("Atualizar").clicked() {
                    action = Some(ExportUiAction::ReloadTimeline);
                }

                let time_readout = format!(
                    "{} / {}",
                    crate::ui::timeline::format_timeline_clock(playhead_ms, true),
                    crate::ui::timeline::format_timeline_clock(session_duration_ms, true),
                );
                ui.monospace(
                    egui::RichText::new(time_readout)
                        .size(12.5_f32)
                        .color(egui::Color32::from_gray(230)),
                );

                ui.separator();

                // --- CENTRO: controles de reprodução e marcadores rápidos ---
                let has_session = selected_session_id.is_some();
                if ui
                    .add_enabled(has_session, egui::Button::new("-10s"))
                    .on_hover_text("Voltar 10 segundos")
                    .clicked()
                {
                    action = Some(ExportUiAction::SeekRelativeMs(-10_000));
                }

                let play_label = if is_playing { "Pausar" } else { "Play" };
                let play_fill = if is_playing {
                    egui::Color32::from_rgb(60, 74, 98)
                } else {
                    egui::Color32::from_rgb(48, 92, 148)
                };
                if ui
                    .add_enabled(
                        has_session,
                        egui::Button::new(egui::RichText::new(play_label).strong()).fill(play_fill),
                    )
                    .on_hover_text("Reproduzir / Pausar (tecla Espaço)")
                    .clicked()
                {
                    action = Some(ExportUiAction::TogglePlayPause);
                }

                if ui
                    .add_enabled(has_session, egui::Button::new("+10s"))
                    .on_hover_text("Avançar 10 segundos")
                    .clicked()
                {
                    action = Some(ExportUiAction::SeekRelativeMs(10_000));
                }

                ui.separator();

                if ui
                    .add_enabled(
                        has_session,
                        egui::Button::new(
                            egui::RichText::new("Selecionar clipe")
                                .strong()
                                .color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(45, 118, 178)),
                    )
                    .on_hover_text(
                        "Cria um clipe de 30 s ao redor do playhead e aproxima o zoom (tecla C)",
                    )
                    .clicked()
                {
                    action = Some(ExportUiAction::SelectClipAroundPlayhead);
                }

                if ui
                    .add_enabled_ui(has_session, |ui| ui.small_button("Início aqui"))
                    .inner
                    .on_hover_text("Marcar o início do corte na posição atual do playhead (tecla [)")
                    .clicked()
                {
                    action = Some(ExportUiAction::SetInAtPlayhead);
                }
                if ui
                    .add_enabled_ui(has_session, |ui| ui.small_button("Fim aqui"))
                    .inner
                    .on_hover_text("Marcar o fim do corte na posição atual do playhead (tecla ])")
                    .clicked()
                {
                    action = Some(ExportUiAction::SetOutAtPlayhead);
                }

                // --- DIREITA: seletor compacto Mixado / Para Edição + Exportar Clipe + Focar / Limpar corte ---
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_export = controller.has_valid_selection();

                    if ui
                        .add_enabled(
                            can_export,
                            egui::Button::new(
                                egui::RichText::new("Exportar Clipe")
                                    .strong()
                                    .color(egui::Color32::WHITE),
                            )
                            .fill(egui::Color32::from_rgb(38, 132, 212)),
                        )
                        .on_hover_text(match controller.selected_mode {
                            ExportMode::Mixed => ExportSplitAction::ExportClipMixed.tracks_summary(),
                            ExportMode::Editing => {
                                ExportSplitAction::ExportForEditingMultitrack.tracks_summary()
                            }
                        })
                        .on_disabled_hover_text(
                            "Clique em 'Selecionar clipe' (tecla C) para marcar o trecho antes de exportar",
                        )
                        .clicked()
                    {
                        action = Some(ExportUiAction::ExportPrimary);
                    }

                    if drive_compiled
                        && ui
                            .add_enabled_ui(can_export, |ui| ui.small_button("Drive"))
                            .inner
                            .on_hover_text("Exportar e enviar para o Google Drive")
                            .clicked()
                    {
                        action = Some(ExportUiAction::SplitButton(
                            ExportSplitAction::ExportAndUploadDrive,
                        ));
                    }

                    if can_export {
                        if ui
                            .small_button("Limpar corte")
                            .on_hover_text("Remover a seleção de corte atual")
                            .clicked()
                        {
                            action = Some(ExportUiAction::ClearTrim);
                        }
                        if ui
                            .small_button("Focar no corte")
                            .on_hover_text("Aproximar o zoom na área selecionada para ajuste fino")
                            .clicked()
                        {
                            action = Some(ExportUiAction::FocusOnTrim);
                        }
                    }

                    // Seletor compacto de modo (`Mixado` / `Para Edição`).
                    let editing_selected = controller.selected_mode == ExportMode::Editing;
                    if ui
                        .selectable_label(editing_selected, "Para Edição")
                        .on_hover_text(
                            "Exporta Vídeo + faixas separadas de áudio (Jogo, Discord e Microfone)",
                        )
                        .clicked()
                        && !editing_selected
                    {
                        action = Some(ExportUiAction::SelectMode(ExportMode::Editing));
                    }
                    let mixed_selected = controller.selected_mode == ExportMode::Mixed;
                    if ui
                        .selectable_label(mixed_selected, "Mixado")
                        .on_hover_text("Exporta Vídeo + trilha de áudio mixada pronta para compartilhar")
                        .clicked()
                        && !mixed_selected
                    {
                        action = Some(ExportUiAction::SelectMode(ExportMode::Mixed));
                    }
                });
            });

            // Linha secundária limpa: resumo único do corte (com estimativa em RAM ou plano ativo) + pausa se aplicável.
            if controller.has_valid_selection() {
                ui.add_space(4.0_f32);
                let est_bytes = controller
                    .active_plan
                    .as_ref()
                    .map(|p| p.estimated_output_bytes)
                    .or(controller.local_estimated_bytes);
                let summary = crate::ui::timeline::format_trim_summary(
                    controller.requested_in_ms,
                    controller.requested_out_ms,
                    controller.snapped_in_ms,
                    est_bytes,
                );

                ui.horizontal_wrapped(|ui| {
                    ui.small(
                        egui::RichText::new(&summary.main_line)
                            .color(egui::Color32::from_gray(225)),
                    );
                    if let Some(note) = &summary.preroll_note {
                        ui.small(
                            egui::RichText::new(format!("({note})"))
                                .color(egui::Color32::from_rgb(115, 205, 155)),
                        )
                        .on_hover_text(
                            "Para exportar sem recodificar e sem perder qualidade, o vídeo começa no keyframe IDR imediatamente anterior ao ponto escolhido.",
                        );
                    }

                    let plan_runs = controller.active_plan.as_ref().map(|p| p.run_count).unwrap_or(0);
                    let plan_pause_ms = controller
                        .active_plan
                        .as_ref()
                        .map(|p| p.compacted_pause_ms)
                        .unwrap_or(0);
                    let effective_runs = plan_runs.max(pause_hint_runs);
                    let effective_pause_ms = plan_pause_ms.max(pause_hint_ms);

                    if effective_runs > 1 || effective_pause_ms > 0 {
                        ui.separator();
                        ui.small(
                            egui::RichText::new(format!(
                                "Pausa de {} na seleção:",
                                crate::ui::timeline::format_duration_compact(effective_pause_ms)
                            ))
                            .color(egui::Color32::from_rgb(235, 190, 75)),
                        );
                        let compact_selected =
                            controller.multi_run_strategy == MultiRunStrategy::CompactWithElst;
                        if ui
                            .add_enabled_ui(!pause_requires_split, |ui| {
                                ui.selectable_label(compact_selected, "Juntar pausas")
                            })
                            .inner
                            .on_hover_text("Gera um único MP4 removendo a pausa")
                            .clicked()
                            && !compact_selected
                        {
                            action = Some(ExportUiAction::SwitchStrategy(
                                MultiRunStrategy::CompactWithElst,
                            ));
                        }
                        let split_selected =
                            controller.multi_run_strategy == MultiRunStrategy::SplitByRunNo;
                        if ui
                            .selectable_label(split_selected, "Dividir por trecho")
                            .on_hover_text("Gera arquivos separados para cada trecho gravado")
                            .clicked()
                            && !split_selected
                        {
                            action = Some(ExportUiAction::SwitchStrategy(
                                MultiRunStrategy::SplitByRunNo,
                            ));
                        }
                    }
                });
            }

            let is_default_hint = controller.last_feedback
                == "Navegue pela timeline e clique em 'Selecionar clipe' (C) para marcar um trecho."
                || controller.last_feedback == "Selecione um intervalo In/Out na linha do tempo.";
            if let Some(err) = &controller.last_error {
                ui.add_space(2.0_f32);
                ui.colored_label(egui::Color32::from_rgb(235, 95, 95), err);
            } else if !controller.last_feedback.is_empty()
                && (!is_default_hint || !controller.has_valid_selection())
            {
                ui.add_space(2.0_f32);
                ui.small(
                    egui::RichText::new(&controller.last_feedback)
                        .color(egui::Color32::from_gray(175)),
                );
            }
        });

    action
}

/// Compatibilidade mantida para chamadas legadas: delega para o novo layout compacto sem botões manuais de IDR.
pub fn render_export_controls(
    ui: &mut egui::Ui,
    controller: &mut SelectionExportController,
    drive_compiled: bool,
    pause_hint_runs: usize,
    pause_hint_ms: u64,
    pause_requires_split: bool,
) -> Option<ExportUiAction> {
    let dur = controller
        .requested_out_ms
        .saturating_sub(controller.requested_in_ms);
    render_steam_transport_and_export_bar(
        ui,
        controller,
        &[],
        controller.session_id,
        controller.requested_in_ms,
        dur,
        false,
        drive_compiled,
        pause_hint_runs,
        pause_hint_ms,
        pause_requires_split,
    )
}

/// Renderiza a fila e o histórico recente de exportações com estado, progresso e cancelamento.
pub fn render_exports_history_panel(
    ui: &mut egui::Ui,
    exports: &[ExportOutcomeRecord],
) -> Option<ExportUiAction> {
    let mut action = None;

    ui.horizontal(|ui| {
        ui.heading("Fila e Histórico de Exportações");
        if ui.button("Atualizar lista").clicked() {
            action = Some(ExportUiAction::RefreshExports);
        }
    });
    ui.separator();

    if exports.is_empty() {
        ui.label("Nenhuma exportação registrada ainda.");
        return action;
    }

    egui::ScrollArea::vertical().show(ui, |ui| {
        for item in exports {
            let exp = &item.export;
            let (badge, color, progress) = match exp.state {
                ExportDbState::Planning => ("Planejando", egui::Color32::from_rgb(170, 170, 210), 0.10),
                ExportDbState::AwaitingTail => ("Aguardando cauda", egui::Color32::from_rgb(230, 185, 60), 0.25),
                ExportDbState::Queued => ("Na fila", egui::Color32::from_rgb(110, 175, 235), 0.45),
                ExportDbState::Remuxing => ("Remuxando", egui::Color32::from_rgb(80, 195, 230), 0.75),
                ExportDbState::LocalReady => ("Pronto (local)", egui::Color32::from_rgb(90, 210, 120), 1.0),
                ExportDbState::Failed => ("Falhou", egui::Color32::from_rgb(230, 85, 85), 1.0),
                ExportDbState::Cancelled => ("Cancelado", egui::Color32::from_rgb(155, 155, 155), 1.0),
            };

            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.strong(format!("#{} - {}", exp.export_id, exp.game_name));
                    ui.colored_label(color, format!("[{badge}]"));
                    ui.label(format!("Modo: {}", exp.mode));
                    let range_in = item.actual_in_ms.unwrap_or(exp.in_ms);
                    let range_out = item.actual_out_ms.unwrap_or(exp.out_ms);
                    ui.label(format!(
                        "{} -> {}",
                        format_ms_short(range_in),
                        format_ms_short(range_out)
                    ));
                    if let Some(size) = item.local_size_bytes {
                        ui.label(format!("{:.2} MB", size as f64 / 1_000_000.0));
                    }
                    if !exp.state.is_terminal() && ui.button("Cancelar").clicked() {
                        action = Some(ExportUiAction::CancelExportJob(exp.export_id));
                    }
                });

                ui.add(egui::ProgressBar::new(progress).desired_height(6.0));
                let resolved_paths = item.resolved_output_paths();
                if resolved_paths.len() <= 1 {
                    let display_path = resolved_paths
                        .first()
                        .map(String::as_str)
                        .unwrap_or(exp.local_path.as_str());
                    ui.horizontal_wrapped(|ui| {
                        ui.small(format!("Arquivo: {display_path}"));
                        if exp.state == ExportDbState::LocalReady
                            && !display_path.is_empty()
                            && ui.small_button("Mostrar no Explorer").clicked()
                        {
                            action =
                                Some(ExportUiAction::RevealInExplorer(display_path.to_string()));
                        }
                    });
                } else {
                    ui.small(format!("Arquivos ({} partes):", resolved_paths.len()));
                    for (idx, part_path) in resolved_paths.iter().enumerate() {
                        ui.horizontal_wrapped(|ui| {
                            ui.small(format!("Parte {:02}: {part_path}", idx + 1));
                            if exp.state == ExportDbState::LocalReady
                                && ui.small_button("Mostrar no Explorer").clicked()
                            {
                                action =
                                    Some(ExportUiAction::RevealInExplorer(part_path.clone()));
                            }
                        });
                    }
                }
                if let Some(code) = &item.error_code {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 110, 110),
                        format!("Código de erro: {code}"),
                    );
                }
            });
            ui.add_space(4.0);
        }
    });

    action
}

pub fn format_ms_short(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let rem_ms = ms % 1_000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}.{rem_ms:03}")
}
