use crate::daemon::config::{
    AppConfig, ConfigPatch, DEFAULT_ESTIMATED_JPEG_BYTES, DEFAULT_THUMBNAIL_INTERVAL_SECS,
    GB_DECIMAL,
};
use crate::daemon::shortcuts::ShortcutBinding;
use crate::ipc::protocol::OptionalService;
use crate::store::index::GameRecord;
use crate::ui::timeline::color32_from_rgb;
use eframe::egui;
use std::path::PathBuf;

/// Rascunho editável das configurações essenciais do MVP no processo `--ui`.
#[derive(Debug, Clone)]
pub struct SettingsDraft {
    pub config: AppConfig,
    pub buffer_root_text: String,
    pub export_root_text: String,
    pub allowlist_text: String,
    pub blocklist_text: String,
    pub shortcuts: Vec<ShortcutBinding>,
    pub known_games: Vec<GameRecord>,
    pub managed_bytes: u64,
    pub free_volume_bytes: u64,
    pub dirty: bool,
    pub status_message: String,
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
        let allowlist_text = config.allowlist.join("\n");
        let blocklist_text = config.blocklist.join("\n");
        Self {
            config,
            buffer_root_text,
            export_root_text,
            allowlist_text,
            blocklist_text,
            shortcuts,
            known_games,
            managed_bytes,
            free_volume_bytes,
            dirty: false,
            status_message: String::new(),
        }
    }

    pub fn build_patch(&self) -> ConfigPatch {
        let parse_lines = |raw: &str| -> Vec<String> {
            raw.lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty())
                .map(|l| l.to_string())
                .collect()
        };

        ConfigPatch {
            buffer_root: Some(PathBuf::from(self.buffer_root_text.trim())),
            export_root: Some(PathBuf::from(self.export_root_text.trim())),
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
            allow_software_h264: Some(self.config.allow_software_h264),
            ultrawide_16_9_crop: Some(self.config.ultrawide_16_9_crop),
            audio: Some(self.config.audio.clone()),
            allowlist: Some(parse_lines(&self.allowlist_text)),
            blocklist: Some(parse_lines(&self.blocklist_text)),
            known_catalog: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SettingsUiAction {
    SaveConfig {
        expected_revision: u64,
        patch: ConfigPatch,
    },
    ReloadConfig,
    TestOptionalService(OptionalService),
}

/// Renderiza o painel de configurações essenciais do MVP (seção 10 / B9):
/// - Armazenamento com estimador de orçamento ao vivo (seção 7.3)
/// - Captura e Áudio (resolução, FPS, bitrates, ganhos, mute, microfone)
/// - Atalhos globais registrados
/// - Lista de jogos (allowlist, blocklist e catálogo SQLite com cores determinísticas)
/// - Fronteira explícita `Unsupported` para integrações opcionais B11–B13 (Discord RPC / Google Drive)
pub fn render_settings_panel(
    ui: &mut egui::Ui,
    draft: &mut SettingsDraft,
    discord_rpc_compiled: bool,
    drive_compiled: bool,
) -> Option<SettingsUiAction> {
    let mut action = None;

    egui::ScrollArea::vertical().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.heading("Configurações do MVP");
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
        });
        if !draft.status_message.is_empty() {
            ui.small(&draft.status_message);
        }
        ui.separator();

        // 1) Armazenamento + Estimador de Orçamento (seção 7.3)
        ui.group(|ui| {
            ui.strong("Armazenamento e Estimador de Orçamento (GB decimal)");
            ui.horizontal(|ui| {
                ui.label("Pasta do buffer:");
                if ui.text_edit_singleline(&mut draft.buffer_root_text).changed() {
                    draft.dirty = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("Pasta de exports:");
                if ui.text_edit_singleline(&mut draft.export_root_text).changed() {
                    draft.dirty = true;
                }
            });

            let mut retention_mins = (draft.config.retention_secs / 60).clamp(1, 1440);
            if ui
                .add(egui::Slider::new(&mut retention_mins, 1..=1440).text("Retenção desejada (min)"))
                .changed()
            {
                draft.config.retention_secs = retention_mins * 60;
                draft.dirty = true;
            }

            let mut cap_gb = (draft.config.max_buffer_bytes as f64 / GB_DECIMAL as f64).clamp(1.0, 500.0);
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
                .add(egui::Slider::new(&mut reserve_gb, 0.5..=50.0).text("Reserva livre mínima (GB)"))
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
                "Taxa estimada (vídeo + 4×AAC + 2% contêiner + miniaturas): {:.2} MB/s ({} B/s)",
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
                        "1920×1080",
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
                        "2560×1440",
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
                        "1280×720",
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

            let mut video_mbps = (draft.config.video_bitrate_bps as f64 / 1_000_000.0).clamp(1.0, 100.0);
            if ui
                .add(egui::Slider::new(&mut video_mbps, 2.0..=50.0).text("Bitrate H.264 (Mbit/s)"))
                .changed()
            {
                draft.config.video_bitrate_bps = (video_mbps * 1_000_000.0).round() as u64;
                draft.dirty = true;
            }

            let mut aac_kbps = (draft.config.aac_bitrate_bps / 1_000).clamp(64, 320);
            if ui
                .add(egui::Slider::new(&mut aac_kbps, 64..=256).text("Bitrate AAC por faixa (kbit/s)"))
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
                if ui.checkbox(&mut draft.config.audio.game_muted, "Mutar Jogo").changed() {
                    draft.dirty = true;
                }
                if ui
                    .add(egui::Slider::new(&mut draft.config.audio.game_gain, 0.0..=2.0).text("Ganho Jogo"))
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
                if ui.checkbox(&mut draft.config.audio.mic_muted, "Mutar Mic").changed() {
                    draft.dirty = true;
                }
                if ui
                    .add(egui::Slider::new(&mut draft.config.audio.mic_gain, 0.0..=2.0).text("Ganho Mic"))
                    .changed()
                {
                    draft.dirty = true;
                }
            });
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

            ui.columns(2, |cols| {
                cols[0].label("Allowlist (um executável/caminho por linha):");
                if cols[0]
                    .add(egui::TextEdit::multiline(&mut draft.allowlist_text).desired_rows(4))
                    .changed()
                {
                    draft.dirty = true;
                }
                cols[1].label("Blocklist (sempre prevalece sobre allowlist):");
                if cols[1]
                    .add(egui::TextEdit::multiline(&mut draft.blocklist_text).desired_rows(4))
                    .changed()
                {
                    draft.dirty = true;
                }
            });

            if !draft.known_games.is_empty() {
                ui.add_space(4.0);
                ui.label("Jogos registrados no índice SQLite:");
                ui.horizontal_wrapped(|ui| {
                    for g in &draft.known_games {
                        let color = color32_from_rgb(g.color_rgb);
                        ui.colored_label(color, format!("■ {} ({})", g.display_name, g.exe_key));
                    }
                });
            }
        });

        ui.add_space(8.0);

        // 5) Fronteira explícita das extensões B11-B13 (Discord RPC / Google Drive)
        ui.group(|ui| {
            ui.strong("Extensões Opcionais (B11–B13 — fora do núcleo offline MVP)");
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
                    action = Some(SettingsUiAction::TestOptionalService(OptionalService::Discord));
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
