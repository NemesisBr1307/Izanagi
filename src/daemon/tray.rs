use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// Duração padrão do botão rápido "Salvar últimos X segundos" no menu da bandeja.
pub const DEFAULT_TRAY_SAVE_LAST_SECONDS: u32 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayError {
    IconBuild(String),
    MenuBuild(String),
    TrayCreate(String),
}

impl std::fmt::Display for TrayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IconBuild(m) => write!(f, "falha ao construir ícone da bandeja: {m}"),
            Self::MenuBuild(m) => write!(f, "falha ao montar menu da bandeja: {m}"),
            Self::TrayCreate(m) => write!(f, "falha ao criar ícone na bandeja Win32: {m}"),
        }
    }
}

impl std::error::Error for TrayError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenUi,
    ToggleRecording,
    SaveLast(u32),
    Exit,
}

/// Estado atômico da bandeja do `--daemon`, sem qualquer dependência de `tauri::*`.
///
/// A flag `allow_exit` começa em `false` e só é liberada explicitamente quando o usuário escolhe
/// `Sair` na bandeja (ou confirmação explícita equivalente), impedindo encerramentos acidentais
/// do daemon ao fechar a janela `--ui`.
#[derive(Debug, Clone)]
pub struct TrayState {
    allow_exit: Arc<AtomicBool>,
    recording_active: Arc<AtomicBool>,
    save_last_seconds: Arc<AtomicU32>,
}

impl TrayState {
    pub fn new(save_last_seconds: u32) -> Self {
        let clamped = save_last_seconds.max(1);
        Self {
            allow_exit: Arc::new(AtomicBool::new(false)),
            recording_active: Arc::new(AtomicBool::new(false)),
            save_last_seconds: Arc::new(AtomicU32::new(clamped)),
        }
    }

    pub fn allow_exit_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.allow_exit)
    }

    pub fn is_exit_allowed(&self) -> bool {
        self.allow_exit.load(Ordering::SeqCst)
    }

    /// Libera explicitamente o encerramento do processo `--daemon`.
    pub fn request_exit(&self) {
        self.allow_exit.store(true, Ordering::SeqCst);
    }

    /// Bloqueia novamente o encerramento (útil para resets/testes).
    pub fn disallow_exit(&self) {
        self.allow_exit.store(false, Ordering::SeqCst);
    }

    /// Guarda central do ciclo de vida do `--daemon`: só encerra se `allow_exit == true`.
    pub fn can_terminate_daemon(&self) -> bool {
        self.is_exit_allowed()
    }

    pub fn is_recording(&self) -> bool {
        self.recording_active.load(Ordering::SeqCst)
    }

    pub fn set_recording(&self, active: bool) {
        self.recording_active.store(active, Ordering::SeqCst);
    }

    pub fn toggle_recording(&self) -> bool {
        let prev = self.recording_active.fetch_xor(true, Ordering::SeqCst);
        !prev
    }

    pub fn save_last_seconds(&self) -> u32 {
        self.save_last_seconds.load(Ordering::SeqCst)
    }

    pub fn set_save_last_seconds(&self, seconds: u32) {
        self.save_last_seconds.store(seconds.max(1), Ordering::SeqCst);
    }

    pub fn apply_action(&self, action: TrayAction) {
        match action {
            TrayAction::OpenUi => {}
            TrayAction::ToggleRecording => {
                let _ = self.toggle_recording();
            }
            TrayAction::SaveLast(_) => {}
            TrayAction::Exit => {
                self.request_exit();
            }
        }
    }

    pub fn toggle_recording_label(&self) -> &'static str {
        if self.is_recording() {
            "Pausar gravação"
        } else {
            "Iniciar gravação"
        }
    }

    pub fn save_last_label(&self) -> String {
        format!("Salvar últimos {} segundos", self.save_last_seconds())
    }
}

impl Default for TrayState {
    fn default() -> Self {
        Self::new(DEFAULT_TRAY_SAVE_LAST_SECONDS)
    }
}

/// Gera um ícone RGBA 32×32 vetorial determinístico do Izanagi em memória (sem depender de arquivo externo).
pub fn build_izanagi_tray_icon() -> Result<Icon, TrayError> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let center = (SIZE as f32 - 1.0) * 0.5;
    let outer_r = 14.5_f32;
    let inner_r = 6.0_f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * SIZE + x) * 4;

            if dist <= inner_r {
                // Núcleo vermelho carmesim (indicador de gravação / clipe).
                rgba[idx] = 230;
                rgba[idx + 1] = 57;
                rgba[idx + 2] = 70;
                rgba[idx + 3] = 255;
            } else if dist <= outer_r {
                // Anel escuro de alto contraste.
                rgba[idx] = 22;
                rgba[idx + 1] = 26;
                rgba[idx + 2] = 34;
                rgba[idx + 3] = 255;
            } else if dist <= outer_r + 1.0 {
                // Borda suave prateada.
                rgba[idx] = 200;
                rgba[idx + 1] = 208;
                rgba[idx + 2] = 220;
                rgba[idx + 3] = 220;
            }
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).map_err(|e| TrayError::IconBuild(e.to_string()))
}

/// Host Win32 real do ícone de bandeja via `tray-icon` (mantido vivo enquanto `--daemon` roda).
pub struct SystemTrayHost {
    _tray_icon: TrayIcon,
    state: TrayState,
    open_ui_id: MenuId,
    toggle_recording_item: MenuItem,
    toggle_recording_id: MenuId,
    save_last_item: MenuItem,
    save_last_id: MenuId,
    exit_id: MenuId,
}

impl SystemTrayHost {
    pub fn create(state: TrayState) -> Result<Self, TrayError> {
        let icon = build_izanagi_tray_icon()?;

        let open_ui_item = MenuItem::new("Abrir interface", true, None);
        let toggle_recording_item = MenuItem::new(state.toggle_recording_label(), true, None);
        let save_last_item = MenuItem::new(state.save_last_label(), true, None);
        let separator = PredefinedMenuItem::separator();
        let exit_item = MenuItem::new("Sair", true, None);

        let open_ui_id = open_ui_item.id().clone();
        let toggle_recording_id = toggle_recording_item.id().clone();
        let save_last_id = save_last_item.id().clone();
        let exit_id = exit_item.id().clone();

        let menu = Menu::new();
        menu.append(&open_ui_item)
            .map_err(|e| TrayError::MenuBuild(e.to_string()))?;
        menu.append(&toggle_recording_item)
            .map_err(|e| TrayError::MenuBuild(e.to_string()))?;
        menu.append(&save_last_item)
            .map_err(|e| TrayError::MenuBuild(e.to_string()))?;
        menu.append(&separator)
            .map_err(|e| TrayError::MenuBuild(e.to_string()))?;
        menu.append(&exit_item)
            .map_err(|e| TrayError::MenuBuild(e.to_string()))?;

        let tray_icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("Izanagi — Gravador e clipador nativo")
            .with_icon(icon)
            .build()
            .map_err(|e| TrayError::TrayCreate(e.to_string()))?;

        Ok(Self {
            _tray_icon: tray_icon,
            state,
            open_ui_id,
            toggle_recording_item,
            toggle_recording_id,
            save_last_item,
            save_last_id,
            exit_id,
        })
    }

    pub fn state(&self) -> &TrayState {
        &self.state
    }

    pub fn sync_menu_labels(&self) {
        self.toggle_recording_item
            .set_text(self.state.toggle_recording_label());
        self.save_last_item.set_text(self.state.save_last_label());
    }

    /// Drena eventos pendentes do menu e do ícone na bandeja, atualizando `allow_exit` e rótulos.
    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut actions = Vec::new();

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.open_ui_id {
                actions.push(TrayAction::OpenUi);
            } else if event.id == self.toggle_recording_id {
                self.state.apply_action(TrayAction::ToggleRecording);
                self.sync_menu_labels();
                actions.push(TrayAction::ToggleRecording);
            } else if event.id == self.save_last_id {
                let seconds = self.state.save_last_seconds();
                actions.push(TrayAction::SaveLast(seconds));
            } else if event.id == self.exit_id {
                self.state.apply_action(TrayAction::Exit);
                actions.push(TrayAction::Exit);
            }
        }

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            match event {
                TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
                | TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } => {
                    actions.push(TrayAction::OpenUi);
                }
                _ => {}
            }
        }

        actions
    }
}
