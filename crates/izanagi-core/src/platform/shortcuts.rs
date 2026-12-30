use crossbeam_channel::Receiver;
use serde::{Deserialize, Serialize};
use std::thread::JoinHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutAction {
    SaveLast,
    ToggleRecording,
    OpenUi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ShortcutModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
}

impl ShortcutModifiers {
    pub const fn ctrl_alt() -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
        }
    }

    pub const fn ctrl_shift_alt() -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: true,
            win: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutBinding {
    pub id: i32,
    pub action: ShortcutAction,
    pub modifiers: ShortcutModifiers,
    pub vk: u32,
    pub label: String,
}

impl ShortcutBinding {
    pub fn default_mvp_bindings() -> Vec<Self> {
        vec![
            Self {
                id: 1,
                action: ShortcutAction::SaveLast,
                modifiers: ShortcutModifiers::ctrl_alt(),
                vk: 0x78, // VK_F9
                label: "Ctrl+Alt+F9".to_string(),
            },
            Self {
                id: 2,
                action: ShortcutAction::ToggleRecording,
                modifiers: ShortcutModifiers::ctrl_alt(),
                vk: 0x79, // VK_F10
                label: "Ctrl+Alt+F10".to_string(),
            },
            Self {
                id: 3,
                action: ShortcutAction::OpenUi,
                modifiers: ShortcutModifiers::ctrl_alt(),
                vk: 0x7A, // VK_F11
                label: "Ctrl+Alt+F11".to_string(),
            },
        ]
    }

    /// Chave normalizada (modificadores + tecla virtual) usada para detectar duplicatas locais.
    pub fn chord_key(&self) -> (ShortcutModifiers, u32) {
        (self.modifiers, self.vk)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutRegistrationOutcome {
    Registered {
        binding: ShortcutBinding,
    },
    Conflict {
        binding: ShortcutBinding,
        reason: String,
    },
    Failed {
        binding: ShortcutBinding,
        reason: String,
    },
}

impl ShortcutRegistrationOutcome {
    pub fn is_registered(&self) -> bool {
        matches!(self, Self::Registered { .. })
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutEvent {
    pub id: i32,
    pub action: ShortcutAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutConflictDetail {
    pub label: String,
    pub reason: String,
}

/// Valida conflitos locais em uma lista de atalhos (mesmo acorde `modifiers + vk` ou `id` duplicado).
pub fn validate_shortcut_bindings(
    bindings: &[ShortcutBinding],
) -> Result<(), ShortcutConflictDetail> {
    let mut seen_chords = std::collections::HashSet::new();
    let mut seen_ids = std::collections::HashSet::new();
    for binding in bindings {
        if binding.vk == 0 {
            return Err(ShortcutConflictDetail {
                label: binding.label.clone(),
                reason: "tecla virtual (vk) inválida (0)".to_string(),
            });
        }
        if !seen_ids.insert(binding.id) {
            return Err(ShortcutConflictDetail {
                label: binding.label.clone(),
                reason: format!("identificador de atalho duplicado: {}", binding.id),
            });
        }
        if !seen_chords.insert(binding.chord_key()) {
            return Err(ShortcutConflictDetail {
                label: binding.label.clone(),
                reason: "combinação de atalho duplicada na mesma configuração".to_string(),
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutError {
    UnsupportedPlatform,
    ThreadSpawn(String),
    StartupFailed(String),
}

impl std::fmt::Display for ShortcutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                write!(f, "atalhos globais RegisterHotKey requerem Windows")
            }
            Self::ThreadSpawn(m) => write!(f, "falha ao criar thread de atalhos globais: {m}"),
            Self::StartupFailed(m) => {
                write!(f, "falha ao inicializar fila de mensagens de atalhos: {m}")
            }
        }
    }
}

impl std::error::Error for ShortcutError {}

/// Gerenciador de atalhos globais Win32 em thread dedicada com `RegisterHotKey` + `MOD_NOREPEAT`
/// e encerramento limpo via `PostThreadMessageW(WM_QUIT)` + `UnregisterHotKey`.
pub struct GlobalShortcutManager {
    #[cfg(windows)]
    thread_id: u32,
    worker: Option<JoinHandle<()>>,
    events_rx: Receiver<ShortcutEvent>,
    report: Vec<ShortcutRegistrationOutcome>,
}

impl GlobalShortcutManager {
    pub fn start(bindings: Vec<ShortcutBinding>) -> Result<Self, ShortcutError> {
        #[cfg(windows)]
        {
            start_windows(bindings)
        }

        #[cfg(not(windows))]
        {
            let _ = bindings;
            Err(ShortcutError::UnsupportedPlatform)
        }
    }

    pub fn registration_report(&self) -> &[ShortcutRegistrationOutcome] {
        &self.report
    }

    pub fn events(&self) -> &Receiver<ShortcutEvent> {
        &self.events_rx
    }

    pub fn poll_events(&self) -> Vec<ShortcutEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.events_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

            if self.thread_id != 0 {
                unsafe {
                    let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
                self.thread_id = 0;
            }
        }

        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GlobalShortcutManager {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(windows)]
fn start_windows(bindings: Vec<ShortcutBinding>) -> Result<GlobalShortcutManager, ShortcutError> {
    use crossbeam_channel::{bounded, unbounded};
    use std::collections::{HashMap, HashSet};
    use std::thread;
    use windows::Win32::Foundation::ERROR_HOTKEY_ALREADY_REGISTERED;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
        MOD_SHIFT, MOD_WIN,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetMessageW, PeekMessageW, MSG, PM_NOREMOVE, WM_HOTKEY,
    };

    fn to_win32_modifiers(m: ShortcutModifiers) -> HOT_KEY_MODIFIERS {
        // MOD_NOREPEAT é obrigatório para impedir disparos repetidos enquanto a tecla fica pressionada.
        let mut flags = MOD_NOREPEAT;
        if m.ctrl {
            flags |= MOD_CONTROL;
        }
        if m.alt {
            flags |= MOD_ALT;
        }
        if m.shift {
            flags |= MOD_SHIFT;
        }
        if m.win {
            flags |= MOD_WIN;
        }
        flags
    }

    let (ready_tx, ready_rx) = bounded::<(u32, Vec<ShortcutRegistrationOutcome>)>(1);
    let (events_tx, events_rx) = unbounded::<ShortcutEvent>();

    let worker = thread::Builder::new()
        .name("izanagi-hotkeys".to_string())
        .spawn(move || {
            let thread_id = unsafe { GetCurrentThreadId() };

            // Garante a criação imediata da fila de mensagens Win32 antes de sinalizar prontidão.
            let mut init_msg = MSG::default();
            unsafe {
                let _ = PeekMessageW(&mut init_msg, None, 0, 0, PM_NOREMOVE);
            }

            let mut seen_chords = HashSet::new();
            let mut registered_map: HashMap<i32, ShortcutAction> = HashMap::new();
            let mut report = Vec::with_capacity(bindings.len());

            for binding in bindings {
                if !seen_chords.insert(binding.chord_key()) {
                    report.push(ShortcutRegistrationOutcome::Conflict {
                        binding,
                        reason: "combinação duplicada na mesma configuração".to_string(),
                    });
                    continue;
                }

                let mods = to_win32_modifiers(binding.modifiers);
                match unsafe { RegisterHotKey(None, binding.id, mods, binding.vk) } {
                    Ok(()) => {
                        registered_map.insert(binding.id, binding.action);
                        report.push(ShortcutRegistrationOutcome::Registered { binding });
                    }
                    Err(err) if err.code() == ERROR_HOTKEY_ALREADY_REGISTERED.to_hresult() => {
                        report.push(ShortcutRegistrationOutcome::Conflict {
                            binding,
                            reason: "atalho já registrado por outro processo ou janela".to_string(),
                        });
                    }
                    Err(err) => {
                        report.push(ShortcutRegistrationOutcome::Failed {
                            binding,
                            reason: err.to_string(),
                        });
                    }
                }
            }

            let _ = ready_tx.send((thread_id, report));

            let mut msg = MSG::default();
            loop {
                let status = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if status.0 <= 0 {
                    // 0 = WM_QUIT, -1 = erro na fila -> sair limpando todos os atalhos.
                    break;
                }
                if msg.message == WM_HOTKEY {
                    let hotkey_id = msg.wParam.0 as i32;
                    if let Some(&action) = registered_map.get(&hotkey_id) {
                        let _ = events_tx.send(ShortcutEvent {
                            id: hotkey_id,
                            action,
                        });
                    }
                }
            }

            for &id in registered_map.keys() {
                unsafe {
                    let _ = UnregisterHotKey(None, id);
                }
            }
        })
        .map_err(|e| ShortcutError::ThreadSpawn(e.to_string()))?;

    let (thread_id, report) = ready_rx
        .recv()
        .map_err(|e| ShortcutError::StartupFailed(e.to_string()))?;

    Ok(GlobalShortcutManager {
        thread_id,
        worker: Some(worker),
        events_rx,
        report,
    })
}
