use crate::audio::{
    dbfs_to_normalized, MicVuMeterState, VU_CLIP_THRESHOLD_DBFS, VU_MIN_DBFS,
    VU_YELLOW_THRESHOLD_DBFS,
};
use crate::daemon::config::{
    AppConfig, ConfigPatch, DEFAULT_ESTIMATED_JPEG_BYTES, DEFAULT_THUMBNAIL_INTERVAL_SECS,
    GB_DECIMAL,
};
use crate::daemon::shortcuts::ShortcutBinding;
use crate::detect::rules::{exe_basename, normalize_exe_key};
use crate::ipc::protocol::OptionalService;
use crate::store::index::GameRecord;
use crate::ui::dialogs::{enumerate_open_windows, DialogTarget, OpenWindowEntry};
use crate::ui::timeline::color32_from_rgb;
use eframe::egui;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Deduplica uma lista de executáveis ou caminhos sem distinção de caixa,
/// removendo espaços/aspas excedentes e preservando a primeira ocorrência legível.
pub fn dedup_exe_list_case_insensitive(items: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for raw in items {
        let cleaned = raw
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim()
            .to_string();
        let key = normalize_exe_key(&cleaned);
        if !key.is_empty() && seen.insert(key) {
            out.push(cleaned);
        }
    }
    out
}

/// Rascunho editável das configurações no processo `--ui`.
#[derive(Debug, Clone)]
pub struct SettingsDraft {
    pub config: AppConfig,
    pub buffer_root_text: String,
    pub export_root_text: String,
    pub allowlist_entries: Vec<String>,
    pub blocklist_entries: Vec<String>,
    pub allowlist_manual_input: String,
    pub blocklist_manual_input: String,
    pub shortcuts: Vec<ShortcutBinding>,
    pub known_games: Vec<GameRecord>,
    pub managed_bytes: u64,
    pub free_volume_bytes: u64,
    pub dirty: bool,
    pub status_message: String,
    pub status_is_error: bool,
    pub window_picker_target: Option<DialogTarget>,
    pub open_windows: Vec<OpenWindowEntry>,
}

impl Default for SettingsDraft {
    fn default() -> Self {
        Self::from_config(
            AppConfig::default(),
            ShortcutBinding::default_mvp_bindings(),
            Vec::new(),
            0,
            50 * GB_DECIMAL,
        )
    }
}

impl SettingsDraft {
    pub fn from_config(
        config: AppConfig,
        shortcuts: Vec<ShortcutBinding>,
        known_games: Vec<GameRecord>,
        managed_bytes: u64,
        free_volume_bytes: u64,
    ) -> Self {
        let buffer_root_text = config.buffer_root.to_string_lossy().to_string();
        let export_root_text = config.export_root.to_string_lossy().to_string();
        let allowlist_entries = dedup_exe_list_case_insensitive(&config.allowlist);
        let blocklist_entries = dedup_exe_list_case_insensitive(&config.blocklist);
        Self {
            config,
            buffer_root_text,
            export_root_text,
            allowlist_entries,
            blocklist_entries,
            allowlist_manual_input: String::new(),
            blocklist_manual_input: String::new(),
            shortcuts,
            known_games,
            managed_bytes,
            free_volume_bytes,
            dirty: false,
            status_message: String::new(),
            status_is_error: false,
            window_picker_target: None,
            open_windows: Vec::new(),
        }
    }

    /// Atualiza o rascunho a partir do daemon apenas se não houver edições pendentes (`dirty == false`).
    /// Métricas somente leitura (espaço livre, bytes gerenciados, atalhos e catálogo) são sempre atualizadas.
    pub fn apply_remote_config_if_clean(
        &mut self,
        config: AppConfig,
        shortcuts: Vec<ShortcutBinding>,
        known_games: Vec<GameRecord>,
        managed_bytes: u64,
        free_volume_bytes: u64,
    ) -> bool {
        self.shortcuts = shortcuts;
        self.known_games = known_games;
        self.managed_bytes = managed_bytes;
        self.free_volume_bytes = free_volume_bytes;

        if self.dirty {
            return false;
        }

        self.buffer_root_text = config.buffer_root.to_string_lossy().to_string();
        self.export_root_text = config.export_root.to_string_lossy().to_string();
        self.allowlist_entries = dedup_exe_list_case_insensitive(&config.allowlist);
        self.blocklist_entries = dedup_exe_list_case_insensitive(&config.blocklist);
        self.config = config;
        true
    }

    pub fn set_feedback(&mut self, message: impl Into<String>, is_error: bool) {
        self.status_message = message.into();
        self.status_is_error = is_error;
    }

    pub fn set_buffer_root(&mut self, path: PathBuf) {
        self.buffer_root_text = path.to_string_lossy().to_string();
        self.dirty = true;
    }

    pub fn set_export_root(&mut self, path: PathBuf) {
        self.export_root_text = path.to_string_lossy().to_string();
        self.dirty = true;
    }

    pub fn add_allowlist_entry(&mut self, raw: &str) -> bool {
        Self::push_unique_entry(&mut self.allowlist_entries, raw, &mut self.dirty)
    }

    pub fn add_blocklist_entry(&mut self, raw: &str) -> bool {
        Self::push_unique_entry(&mut self.blocklist_entries, raw, &mut self.dirty)
    }

    pub fn remove_allowlist_entry(&mut self, idx: usize) -> bool {
        if idx < self.allowlist_entries.len() {
            self.allowlist_entries.remove(idx);
            self.dirty = true;
            true
        } else {
            false
        }
    }

    pub fn remove_blocklist_entry(&mut self, idx: usize) -> bool {
        if idx < self.blocklist_entries.len() {
            self.blocklist_entries.remove(idx);
            self.dirty = true;
            true
        } else {
            false
        }
    }

    fn push_unique_entry(list: &mut Vec<String>, raw: &str, dirty: &mut bool) -> bool {
        let cleaned = raw
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim()
            .to_string();
        let key = normalize_exe_key(&cleaned);
        if key.is_empty() {
            return false;
        }
        if list.iter().any(|existing| normalize_exe_key(existing) == key) {
            return false;
        }
        list.push(cleaned);
        *dirty = true;
        true
    }

    pub fn build_patch(&self) -> ConfigPatch {
        let clean_path = |raw: &str| -> PathBuf {
            let trimmed = raw
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .trim();
            PathBuf::from(trimmed)
        };

        ConfigPatch {
            buffer_root: Some(clean_path(&self.buffer_root_text)),
            export_root: Some(clean_path(&self.export_root_text)),
            max_width: Some(self.config.max_width),
            max_height: Some(self.config.max_height),
            fps: Some(self.config.fps),
            video_bitrate_bps: Some(self.config.video_bitrate_bps),
            aac_bitrate_bps: Some(self.config.aac_bitrate_bps),
            retention_secs: Some(self.config.retention_secs),
            max_buffer_bytes: Some(self.config.max_buffer_bytes),
            min_free_reserve_bytes: Some(self.config.min_free_reserve_bytes),
            pause_resource_release_ms: Some(self.config.pause_resource_release_ms),
            stability_ms: Some(self.config.stability_ms),
            strict_mode: Some(self.config.strict_mode),
            auto_record_on_start: Some(self.config.auto_record_on_start),
            pause_when_minimized: Some(self.config.pause_when_minimized),
            pause_on_focus_loss: Some(self.config.pause_on_focus_loss),
            allow_software_h264: Some(self.config.allow_software_h264),
            ultrawide_16_9_crop: Some(self.config.ultrawide_16_9_crop),
            audio: Some(self.config.audio.clone()),
            allowlist: Some(dedup_exe_list_case_insensitive(&self.allowlist_entries)),
            blocklist: Some(dedup_exe_list_case_insensitive(&self.blocklist_entries)),
            known_catalog: None,
        }
    }
}

/// Estado local da interface para o medidor VU em tempo real do microfone na aba Configurações.
#[derive(Debug, Clone, Default)]
pub struct MicTestUiState {
    pub active: bool,
    pub meter: MicVuMeterState,
    pub device_name: Option<String>,
    pub error: Option<String>,
    pub using_active_recording: bool,
}

#[derive(Debug, Clone)]
pub enum SettingsUiAction {
    SaveConfig {
        expected_revision: u64,
        patch: ConfigPatch,
    },
    ReloadConfig,
    PickFolder(DialogTarget),
    PickExecutables(DialogTarget),
    TestOptionalService(OptionalService),
    ToggleMicTest(bool),
}

fn split_display_name_and_path(entry: &str) -> (String, Option<&str>) {
    let trimmed = entry.trim();
    if trimmed.contains('\\') || trimmed.contains('/') {
        let base = std::path::Path::new(trimmed)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| exe_basename(&normalize_exe_key(trimmed)).to_string());
        (base, Some(trimmed))
    } else {
        (trimmed.to_string(), None)
    }
}

/// Renderiza o painel de configurações no processo `--ui`:
/// - Cabeçalho fixo com botão Salvar e feedback colorido imediato
/// - Armazenamento com seletor nativo de pastas (`IFileOpenDialog`) e estimador de orçamento
/// - Captura e Áudio
/// - Atalhos globais
/// - Lista de jogos interativa (Allowlist / Blocklist com seletor `.exe` e seletor de janelas abertas)
/// - Extensões Opcionais (B11-B13)
pub fn render_settings_panel(
    ui: &mut egui::Ui,
    draft: &mut SettingsDraft,
    mic_test: &MicTestUiState,
    discord_rpc_compiled: bool,
    drive_compiled: bool,
    dialog_open: bool,
) -> Option<SettingsUiAction> {
    let mut action = None;

    // Cabeçalho fixo fora do ScrollArea para que o botão Salvar e o feedback fiquem sempre visíveis.
    ui.horizontal_wrapped(|ui| {
        ui.heading("Configurações");
        ui.separator();
        ui.small(format!("Revisão atual: {}", draft.config.revision));
        if ui.button("Recarregar do daemon").clicked() {
            action = Some(SettingsUiAction::ReloadConfig);
        }
        if ui
            .add_enabled(
                draft.dirty,
                egui::Button::new("Salvar configurações")
                    .fill(egui::Color32::from_rgb(42, 130, 195)),
            )
            .clicked()
        {
            action = Some(SettingsUiAction::SaveConfig {
                expected_revision: draft.config.revision,
                patch: draft.build_patch(),
            });
        }
        if draft.dirty {
            ui.colored_label(
                egui::Color32::from_rgb(235, 190, 75),
                "Alterações não salvas",
            );
        }
        if !draft.status_message.is_empty() {
            let color = if draft.status_is_error {
                egui::Color32::from_rgb(235, 95, 95)
            } else {
                egui::Color32::from_rgb(95, 215, 135)
            };
            ui.colored_label(color, &draft.status_message);
        }
    });
    ui.separator();

    egui::ScrollArea::vertical().show(ui, |ui| {
        // 1) Armazenamento + Estimador de Orçamento (seção 7.3)
        ui.group(|ui| {
            ui.strong("Armazenamento e Estimador de Orçamento (GB decimal)");
            ui.horizontal(|ui| {
                ui.label("Pasta do buffer:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut draft.buffer_root_text)
                            .desired_width((ui.available_width() - 120.0).max(200.0)),
                    )
                    .changed()
                {
                    draft.dirty = true;
                }
                if ui
                    .add_enabled(!dialog_open, egui::Button::new("Procurar..."))
                    .clicked()
                {
                    action = Some(SettingsUiAction::PickFolder(DialogTarget::BufferRoot));
                }
            });
            ui.horizontal(|ui| {
                ui.label("Pasta de exports:");
                if ui
                    .add(
                        egui::TextEdit::singleline(&mut draft.export_root_text)
                            .desired_width((ui.available_width() - 120.0).max(200.0)),
                    )
                    .changed()
                {
                    draft.dirty = true;
                }
                if ui
                    .add_enabled(!dialog_open, egui::Button::new("Procurar..."))
                    .clicked()
                {
                    action = Some(SettingsUiAction::PickFolder(DialogTarget::ExportRoot));
                }
            });

            let mut retention_mins = (draft.config.retention_secs / 60).clamp(1, 1440);
            if ui
                .add(
                    egui::Slider::new(&mut retention_mins, 1..=1440)
                        .text("Retenção desejada (min)"),
                )
                .changed()
            {
                draft.config.retention_secs = retention_mins * 60;
                draft.dirty = true;
            }

            let mut cap_gb =
                (draft.config.max_buffer_bytes as f64 / GB_DECIMAL as f64).clamp(1.0, 500.0);
            if ui
                .add(egui::Slider::new(&mut cap_gb, 1.0..=250.0).text("Teto do buffer (GB)"))
                .changed()
            {
                draft.config.max_buffer_bytes = (cap_gb * GB_DECIMAL as f64).round() as u64;
                draft.dirty = true;
            }

            let mut reserve_gb =
                (draft.config.min_free_reserve_bytes as f64 / GB_DECIMAL as f64).clamp(0.5, 100.0);
            if ui
                .add(
                    egui::Slider::new(&mut reserve_gb, 0.5..=50.0)
                        .text("Reserva livre mínima (GB)"),
                )
                .changed()
            {
                draft.config.min_free_reserve_bytes = (reserve_gb * GB_DECIMAL as f64).round() as u64;
                draft.dirty = true;
            }

            let est = draft.config.estimate_storage_budget(
                draft.managed_bytes,
                draft.free_volume_bytes,
                DEFAULT_ESTIMATED_JPEG_BYTES,
                DEFAULT_THUMBNAIL_INTERVAL_SECS,
            );
            ui.separator();
            ui.label(format!(
                "Taxa estimada (vídeo + 4xAAC + 2% contêiner + miniaturas): {:.2} MB/s ({} B/s)",
                est.bytes_per_second as f64 / 1_000_000.0,
                est.bytes_per_second
            ));
            ui.label(format!(
                "Consumo para retenção desejada ({} min): {:.2} GB | Orçamento efetivo: {:.2} GB | Livre no volume: {:.2} GB",
                est.desired_retention_secs / 60,
                est.estimated_retention_gb_decimal,
                est.effective_budget_bytes as f64 / GB_DECIMAL as f64,
                draft.free_volume_bytes as f64 / GB_DECIMAL as f64
            ));
            ui.colored_label(
                egui::Color32::from_rgb(100, 210, 140),
                format!(
                    "Duração efetiva estimada no volume: {} min ({} h {:02} min)",
                    est.effective_duration_secs / 60,
                    est.effective_duration_secs / 3600,
                    (est.effective_duration_secs % 3600) / 60
                ),
            );
        });

        ui.add_space(8.0);

        // 2) Captura e Áudio
        ui.group(|ui| {
            ui.strong("Captura de Vídeo (H.264/AVC) e Áudio (4 trilhas AAC)");
            ui.horizontal_wrapped(|ui| {
                ui.label("Resolução máxima:");
                if ui
                    .selectable_label(
                        draft.config.max_width == 1920 && draft.config.max_height == 1080,
                        "1920x1080",
                    )
                    .clicked()
                {
                    draft.config.max_width = 1920;
                    draft.config.max_height = 1080;
                    draft.dirty = true;
                }
                if ui
                    .selectable_label(
                        draft.config.max_width == 2560 && draft.config.max_height == 1440,
                        "2560x1440",
                    )
                    .clicked()
                {
                    draft.config.max_width = 2560;
                    draft.config.max_height = 1440;
                    draft.dirty = true;
                }
                if ui
                    .selectable_label(
                        draft.config.max_width == 1280 && draft.config.max_height == 720,
                        "1280x720",
                    )
                    .clicked()
                {
                    draft.config.max_width = 1280;
                    draft.config.max_height = 720;
                    draft.dirty = true;
                }
            });

            if ui
                .add(egui::Slider::new(&mut draft.config.fps, 15..=120).text("FPS alvo"))
                .changed()
            {
                draft.dirty = true;
            }

            let mut video_mbps =
                (draft.config.video_bitrate_bps as f64 / 1_000_000.0).clamp(1.0, 100.0);
            if ui
                .add(
                    egui::Slider::new(&mut video_mbps, 2.0..=50.0)
                        .text("Bitrate H.264 (Mbit/s)"),
                )
                .changed()
            {
                draft.config.video_bitrate_bps = (video_mbps * 1_000_000.0).round() as u64;
                draft.dirty = true;
            }

            let mut aac_kbps = (draft.config.aac_bitrate_bps / 1_000).clamp(64, 320);
            if ui
                .add(
                    egui::Slider::new(&mut aac_kbps, 64..=256)
                        .text("Bitrate AAC por faixa (kbit/s)"),
                )
                .changed()
            {
                draft.config.aac_bitrate_bps = aac_kbps * 1_000;
                draft.dirty = true;
            }

            if ui
                .checkbox(
                    &mut draft.config.ultrawide_16_9_crop,
                    "Recorte centralizado 16:9 em monitores ultrawide",
                )
                .changed()
            {
                draft.dirty = true;
            }
            if ui
                .checkbox(
                    &mut draft.config.allow_software_h264,
                    "Permitir fallback H.264 por software (perfil reduzido)",
                )
                .changed()
            {
                draft.dirty = true;
            }

            ui.separator();
            if ui
                .checkbox(
                    &mut draft.config.audio.microphone_enabled,
                    "Habilitar captura de Microfone (escolha explícita)",
                )
                .changed()
            {
                draft.dirty = true;
            }

            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut draft.config.audio.game_muted, "Mutar Jogo")
                    .changed()
                {
                    draft.dirty = true;
                }
                if ui
                    .add(
                        egui::Slider::new(&mut draft.config.audio.game_gain, 0.0..=2.0)
                            .text("Ganho Jogo"),
                    )
                    .changed()
                {
                    draft.dirty = true;
                }
            });
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut draft.config.audio.discord_muted, "Mutar Discord")
                    .changed()
                {
                    draft.dirty = true;
                }
                if ui
                    .add(
                        egui::Slider::new(&mut draft.config.audio.discord_gain, 0.0..=2.0)
                            .text("Ganho Discord"),
                    )
                    .changed()
                {
                    draft.dirty = true;
                }
            });
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut draft.config.audio.mic_muted, "Mutar Mic")
                    .changed()
                {
                    draft.dirty = true;
                }
                if ui
                    .add(
                        egui::Slider::new(&mut draft.config.audio.mic_gain, 0.0..=2.0)
                            .text("Ganho Mic"),
                    )
                    .changed()
                {
                    draft.dirty = true;
                }
            });

            ui.add_space(4.0);
            render_mic_vu_tester(ui, draft, mic_test, &mut action);
        });

        ui.add_space(8.0);

        // 3) Atalhos Globais
        ui.group(|ui| {
            ui.strong("Atalhos Globais (Win32 RegisterHotKey + MOD_NOREPEAT)");
            for binding in &draft.shortcuts {
                ui.horizontal(|ui| {
                    ui.label(format!("{:?}:", binding.action));
                    ui.monospace(&binding.label);
                });
            }
        });

        ui.add_space(8.0);

        // 4) Lista de Jogos e Regras de Detecção
        ui.group(|ui| {
            ui.strong("Lista de Jogos e Regras de Detecção");
            if ui
                .checkbox(
                    &mut draft.config.auto_record_on_start,
                    "Armar gravação automática ao iniciar daemon",
                )
                .changed()
            {
                draft.dirty = true;
            }
            if ui
                .checkbox(
                    &mut draft.config.strict_mode,
                    "Modo estrito (aceitar apenas executáveis na allowlist explícita)",
                )
                .changed()
            {
                draft.dirty = true;
            }
            if ui
                .checkbox(
                    &mut draft.config.pause_when_minimized,
                    "Pausar gravação quando o jogo for minimizado",
                )
                .changed()
            {
                draft.dirty = true;
            }
            if ui
                .checkbox(
                    &mut draft.config.pause_on_focus_loss,
                    "Pausar gravação ao dar Alt-Tab / perder foco (desmarcado = grava em segundo plano)",
                )
                .changed()
            {
                draft.dirty = true;
            }

            ui.add_space(6.0);
            ui.columns(2, |cols| {
                // Coluna 0: Allowlist
                render_exe_rule_list(
                    &mut cols[0],
                    "Allowlist (jogos autorizados)",
                    "Nenhum jogo na allowlist.",
                    DialogTarget::Allowlist,
                    &mut draft.allowlist_entries,
                    &mut draft.allowlist_manual_input,
                    &mut draft.dirty,
                    &mut draft.window_picker_target,
                    &mut draft.open_windows,
                    dialog_open,
                    &mut action,
                );

                // Coluna 1: Blocklist
                render_exe_rule_list(
                    &mut cols[1],
                    "Blocklist (sempre prevalece sobre allowlist)",
                    "Nenhum executável extra na blocklist.",
                    DialogTarget::Blocklist,
                    &mut draft.blocklist_entries,
                    &mut draft.blocklist_manual_input,
                    &mut draft.dirty,
                    &mut draft.window_picker_target,
                    &mut draft.open_windows,
                    dialog_open,
                    &mut action,
                );
            });

            // Seletor inline de janelas abertas quando ativado para Allowlist ou Blocklist.
            if let Some(target) = draft.window_picker_target {
                ui.add_space(6.0);
                ui.group(|ui| {
                    let target_label = match target {
                        DialogTarget::Allowlist => "Allowlist",
                        DialogTarget::Blocklist => "Blocklist",
                        _ => "Lista",
                    };
                    ui.horizontal(|ui| {
                        ui.strong(format!("Janelas abertas -> {target_label}"));
                        if ui.button("Atualizar janelas").clicked() {
                            draft.open_windows = enumerate_open_windows();
                        }
                        if ui.button("Fechar").clicked() {
                            draft.window_picker_target = None;
                        }
                    });
                    if draft.open_windows.is_empty() {
                        ui.small("Nenhuma janela elegível encontrada no momento.");
                    } else {
                        let windows_snapshot = draft.open_windows.clone();
                        egui::ScrollArea::vertical()
                            .id_salt("open_windows_picker")
                            .max_height(150.0)
                            .show(ui, |ui| {
                                for win in &windows_snapshot {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.strong(&win.exe_name);
                                        ui.small(format!("- {}", win.title));
                                        if ui
                                            .small_button("+ Nome (.exe)")
                                            .on_hover_text(format!("Adicionar '{}'", win.exe_name))
                                            .clicked()
                                        {
                                            let added = match target {
                                                DialogTarget::Allowlist => {
                                                    draft.add_allowlist_entry(&win.exe_name)
                                                }
                                                DialogTarget::Blocklist => {
                                                    draft.add_blocklist_entry(&win.exe_name)
                                                }
                                                _ => false,
                                            };
                                            if added {
                                                draft.set_feedback(
                                                    format!(
                                                        "{} adicionado à {target_label}. Clique em Salvar configurações.",
                                                        win.exe_name
                                                    ),
                                                    false,
                                                );
                                            }
                                        }
                                        if ui
                                            .small_button("+ Caminho completo")
                                            .on_hover_text(&win.exe_path)
                                            .clicked()
                                        {
                                            let added = match target {
                                                DialogTarget::Allowlist => {
                                                    draft.add_allowlist_entry(&win.exe_path)
                                                }
                                                DialogTarget::Blocklist => {
                                                    draft.add_blocklist_entry(&win.exe_path)
                                                }
                                                _ => false,
                                            };
                                            if added {
                                                draft.set_feedback(
                                                    format!(
                                                        "{} adicionado à {target_label}. Clique em Salvar configurações.",
                                                        win.exe_name
                                                    ),
                                                    false,
                                                );
                                            }
                                        }
                                    });
                                }
                            });
                    }
                });
            }

            if !draft.known_games.is_empty() {
                ui.add_space(4.0);
                ui.label("Jogos registrados no índice SQLite:");
                ui.horizontal_wrapped(|ui| {
                    for g in &draft.known_games {
                        let color = color32_from_rgb(g.color_rgb);
                        ui.colored_label(color, format!("* {} ({})", g.display_name, g.exe_key));
                    }
                });
            }
        });

        ui.add_space(8.0);

        // 5) Fronteira explícita das extensões B11-B13 (Discord RPC / Google Drive)
        ui.group(|ui| {
            ui.strong("Extensões Opcionais (B11-B13)");
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "Discord RPC: {}",
                    if discord_rpc_compiled {
                        "compilado"
                    } else {
                        "desativado (Unsupported)"
                    }
                ));
                if ui.button("Validar fronteira Discord").clicked() {
                    action = Some(SettingsUiAction::TestOptionalService(
                        OptionalService::Discord,
                    ));
                }
                ui.separator();
                ui.label(format!(
                    "Google Drive: {}",
                    if drive_compiled {
                        "compilado"
                    } else {
                        "desativado (Unsupported)"
                    }
                ));
                if ui.button("Validar fronteira Drive").clicked() {
                    action = Some(SettingsUiAction::TestOptionalService(
                        OptionalService::GoogleDrive,
                    ));
                }
            });
        });
    });

    action
}

fn render_mic_vu_tester(
    ui: &mut egui::Ui,
    draft: &SettingsDraft,
    mic_test: &MicTestUiState,
    action: &mut Option<SettingsUiAction>,
) {
    ui.horizontal_wrapped(|ui| {
        let button = if mic_test.active {
            egui::Button::new("Parar teste").fill(egui::Color32::from_rgb(165, 65, 65))
        } else {
            egui::Button::new("Testar microfone")
        };
        if ui.add(button).clicked() {
            *action = Some(SettingsUiAction::ToggleMicTest(!mic_test.active));
        }

        // Barra horizontal VU (-60 .. 0 dBFS) com zonas verde/amarela/vermelha e peak-hold.
        let desired = egui::vec2(220.0, 14.0);
        let (rect, _resp) = ui.allocate_exact_size(desired, egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 3.0, egui::Color32::from_gray(28));

        let level = if mic_test.active {
            mic_test.meter.normalized_level()
        } else {
            0.0
        };
        let yellow_norm = dbfs_to_normalized(VU_YELLOW_THRESHOLD_DBFS);
        let red_norm = dbfs_to_normalized(VU_CLIP_THRESHOLD_DBFS);
        let width = rect.width();

        if level > 0.0 {
            let green_end = level.min(yellow_norm);
            if green_end > 0.0 {
                let r = egui::Rect::from_min_max(
                    rect.min,
                    egui::pos2(rect.left() + width * green_end, rect.bottom()),
                );
                painter.rect_filled(r, 2.0, egui::Color32::from_rgb(72, 200, 110));
            }
            if level > yellow_norm {
                let yellow_end = level.min(red_norm);
                let r = egui::Rect::from_min_max(
                    egui::pos2(rect.left() + width * yellow_norm, rect.top()),
                    egui::pos2(rect.left() + width * yellow_end, rect.bottom()),
                );
                painter.rect_filled(r, 0.0, egui::Color32::from_rgb(235, 195, 55));
            }
            if level > red_norm {
                let r = egui::Rect::from_min_max(
                    egui::pos2(rect.left() + width * red_norm, rect.top()),
                    egui::pos2(rect.left() + width * level, rect.bottom()),
                );
                painter.rect_filled(r, 0.0, egui::Color32::from_rgb(235, 70, 70));
            }
        }

        // Marcações discretas da escala (-18 dBFS, -6 dBFS, -1 dBFS).
        for tick_db in [-18.0_f32, VU_YELLOW_THRESHOLD_DBFS, VU_CLIP_THRESHOLD_DBFS] {
            let x = rect.left() + width * dbfs_to_normalized(tick_db);
            painter.line_segment(
                [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                egui::Stroke::new(
                    1.0_f32,
                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, 45),
                ),
            );
        }

        // Indicador peak-hold com decaimento suave.
        if mic_test.active {
            let peak_norm = mic_test.meter.normalized_peak_hold();
            if peak_norm > 0.0 {
                let px = (rect.left() + width * peak_norm).clamp(rect.left() + 1.0, rect.right() - 1.0);
                let peak_color = if mic_test.meter.peak_hold_dbfs >= VU_CLIP_THRESHOLD_DBFS {
                    egui::Color32::from_rgb(255, 90, 90)
                } else if mic_test.meter.peak_hold_dbfs >= VU_YELLOW_THRESHOLD_DBFS {
                    egui::Color32::from_rgb(255, 220, 90)
                } else {
                    egui::Color32::from_gray(240)
                };
                painter.line_segment(
                    [egui::pos2(px, rect.top() + 1.0), egui::pos2(px, rect.bottom() - 1.0)],
                    egui::Stroke::new(2.0_f32, peak_color),
                );
            }
        }

        painter.rect_stroke(
            rect,
            3.0,
            egui::Stroke::new(1.0_f32, egui::Color32::from_gray(75)),
            egui::StrokeKind::Inside,
        );

        let readout = if mic_test.active {
            mic_test.meter.readout()
        } else {
            format!("Inativo ({} dBFS)", VU_MIN_DBFS as i32)
        };
        ui.monospace(readout);

        if mic_test.active && mic_test.meter.is_clipping() {
            ui.colored_label(egui::Color32::from_rgb(245, 75, 75), "CLIP!");
        }
    });

    if let Some(err) = &mic_test.error {
        ui.colored_label(
            egui::Color32::from_rgb(235, 95, 95),
            format!("Teste de microfone indisponível: {err}"),
        );
    } else if mic_test.active {
        let dev = mic_test
            .device_name
            .as_deref()
            .unwrap_or("Microfone padrão do Windows");
        let source = if mic_test.using_active_recording {
            " (via gravação ativa)"
        } else {
            ""
        };
        ui.small(format!(
            "Entrada: {dev}{source} | Zona saudável: -18 a -6 dBFS (ganho/mute do rascunho aplicados ao vivo)"
        ));
    } else {
        ui.small("Teste o volume em tempo real antes de salvar (zona saudável: -18 a -6 dBFS).");
    }

    if mic_test.active && draft.config.audio.mic_muted {
        ui.colored_label(
            egui::Color32::from_rgb(235, 190, 75),
            "Aviso: 'Mutar Mic' está marcado no rascunho — o medidor mostra silêncio.",
        );
    } else if mic_test.active && !draft.config.audio.microphone_enabled {
        ui.small("Nota: captura de microfone está desabilitada para gravação, mas o teste monitora a entrada padrão.");
    }
}

#[allow(clippy::too_many_arguments)]
fn render_exe_rule_list(
    ui: &mut egui::Ui,
    title: &str,
    empty_label: &str,
    target: DialogTarget,
    entries: &mut Vec<String>,
    manual_input: &mut String,
    dirty: &mut bool,
    window_picker_target: &mut Option<DialogTarget>,
    open_windows: &mut Vec<OpenWindowEntry>,
    dialog_open: bool,
    action: &mut Option<SettingsUiAction>,
) {
    ui.group(|ui| {
        ui.strong(title);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!dialog_open, egui::Button::new("Adicionar .exe..."))
                .clicked()
            {
                *action = Some(SettingsUiAction::PickExecutables(target));
            }
            if ui.button("Adicionar janela aberta...").clicked() {
                if *window_picker_target == Some(target) {
                    *window_picker_target = None;
                } else {
                    *open_windows = enumerate_open_windows();
                    *window_picker_target = Some(target);
                }
            }
        });

        ui.horizontal(|ui| {
            let input_resp = ui.add(
                egui::TextEdit::singleline(manual_input)
                    .hint_text("ex.: jogo.exe ou C:\\Jogos\\jogo.exe")
                    .desired_width((ui.available_width() - 86.0).max(120.0)),
            );
            let submit_enter =
                input_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Adicionar").clicked() || submit_enter {
                let raw = manual_input.clone();
                if SettingsDraft::push_unique_entry(entries, &raw, dirty) {
                    manual_input.clear();
                }
            }
        });

        ui.separator();
        if entries.is_empty() {
            ui.small(empty_label);
        } else {
            let mut remove_idx = None;
            egui::ScrollArea::vertical()
                .id_salt(("exe_rule_list", title))
                .max_height(150.0)
                .show(ui, |ui| {
                    for (idx, entry) in entries.iter().enumerate() {
                        let (base, full_opt) = split_display_name_and_path(entry);
                        ui.horizontal(|ui| {
                            let label_resp = ui.strong(&base);
                            if let Some(full) = full_opt {
                                label_resp.on_hover_text(full);
                                ui.small(full).on_hover_text(full);
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Remover").clicked() {
                                        remove_idx = Some(idx);
                                    }
                                },
                            );
                        });
                    }
                });
            if let Some(idx) = remove_idx {
                entries.remove(idx);
                *dirty = true;
            }
        }
    });
}
