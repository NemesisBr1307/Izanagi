use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

/// Rótulo fixo da única janela WebView2 da aplicação (Spec §3.1).
pub const MAIN_WINDOW_LABEL: &str = "main";
/// Argumentos obrigatórios do WebView2 no Windows para decodificação acelerada via D3D11 (Spec §5.2).
pub const WEBVIEW2_BROWSER_ARGS: &str =
    "--use-angle=d3d11 --enable-accelerated-video-decode";
/// Prazo máximo (10 s) do encerramento voluntário antes do timeout de segurança (Spec §3.1).
pub const VOLUNTARY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Duração padrão do atalho "Salvar últimos 30 s" na bandeja.
pub const DEFAULT_SAVE_LAST_SECONDS: u32 = 30;

/// Ação CLI avaliada ANTES de inicializar o Tauri Builder ou single-instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreTauriCliAction {
    Probe,
    Capabilities,
    Help,
    Version,
    RunApp { start_in_tray: bool },
}

/// Interpreta argumentos CLI antes do boot do Tauri (Spec §3.1).
pub fn parse_pre_tauri_args(args: &[String]) -> PreTauriCliAction {
    for arg in args {
        match arg.as_str() {
            "--probe" => return PreTauriCliAction::Probe,
            "--capabilities" => return PreTauriCliAction::Capabilities,
            "--help" | "-h" => return PreTauriCliAction::Help,
            "--version" | "-V" => return PreTauriCliAction::Version,
            _ => {}
        }
    }
    let start_in_tray = args.iter().any(|a| a == "--tray");
    PreTauriCliAction::RunApp { start_in_tray }
}

/// Decide se uma segunda instância recebida pelo `tauri-plugin-single-instance` deve abrir/focar `main`.
/// Quando acionada com `--tray` (ex.: autostart duplicado), encerra silenciosamente sem abrir `main`.
pub fn should_open_main_from_second_instance(argv: &[String]) -> bool {
    !argv.iter().skip(1).any(|a| a == "--tray")
}

/// Diretório persistente do perfil do WebView2 (`%LOCALAPPDATA%\Izanagi\WebView2`).
pub fn webview2_data_directory() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(local).join("Izanagi").join("WebView2")
    } else {
        std::env::temp_dir().join("Izanagi").join("WebView2")
    }
}

/// Estado explícito da janela `main` na máquina de estados (Spec §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainWindowState {
    Ausente,
    Criando {
        generation: u64,
        discard_on_complete: bool,
        reopen_after_discard: bool,
    },
    Aberta {
        generation: u64,
    },
    Destruindo {
        generation: u64,
        reopen_after_destroy: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenDecision {
    CreateWindow { generation: u64 },
    FocusExisting { generation: u64 },
    AlreadyCreating { generation: u64 },
    QueuedReopen { generation: u64 },
    IgnoredShuttingDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreationCompleteDecision {
    ShowAndFocus { generation: u64 },
    DestroySilently { generation: u64 },
    StaleGeneration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreationFailedDecision {
    ResetToAbsent {
        should_reopen: bool,
        ready_to_shutdown_engine: bool,
    },
    StaleGeneration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseDecision {
    DestroyWindowAsync { generation: u64 },
    MarkDiscardCreating { generation: u64 },
    AlreadyDestroying { generation: u64 },
    AlreadyAbsent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeCloseDecision {
    TransitionedToDestroying { generation: u64 },
    AlreadyDestroying { generation: u64 },
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyedDecision {
    TransitionedToAbsent {
        invalidated_generation: u64,
        should_reopen: bool,
        ready_to_shutdown_engine: bool,
    },
    StaleGeneration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitDecision {
    AlreadyShuttingDown,
    ShutdownEngineNow,
    WaitForDestroyThenShutdown {
        generation: u64,
        dispatch_destroy_async: bool,
    },
}

/// Máquina de estados pura e determinística do ciclo de vida de `main` e do encerramento voluntário.
#[derive(Debug, Clone)]
pub struct MainWindowStateMachine {
    state: MainWindowState,
    shutting_down: bool,
    allow_exit: bool,
    engine_shutdown_dispatched: bool,
    next_generation: u64,
}

impl Default for MainWindowStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl MainWindowStateMachine {
    pub fn new() -> Self {
        Self {
            state: MainWindowState::Ausente,
            shutting_down: false,
            allow_exit: false,
            engine_shutdown_dispatched: false,
            next_generation: 1,
        }
    }

    pub fn state(&self) -> MainWindowState {
        self.state
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down
    }

    pub fn allow_exit(&self) -> bool {
        self.allow_exit
    }

    pub fn mark_allow_exit(&mut self) {
        self.allow_exit = true;
    }

    pub fn active_generation(&self) -> Option<u64> {
        match self.state {
            MainWindowState::Aberta { generation } if !self.shutting_down => Some(generation),
            _ => None,
        }
    }

    pub fn is_generation_current(&self, generation: u64) -> bool {
        self.active_generation() == Some(generation)
    }

    /// Solicita abrir ou focar `main` (bandeja, atalho `OpenUi` ou segunda instância).
    pub fn request_open(&mut self) -> OpenDecision {
        if self.shutting_down {
            return OpenDecision::IgnoredShuttingDown;
        }
        match self.state {
            MainWindowState::Ausente => {
                let generation = self.next_generation;
                self.next_generation = self.next_generation.saturating_add(1);
                self.state = MainWindowState::Criando {
                    generation,
                    discard_on_complete: false,
                    reopen_after_discard: false,
                };
                OpenDecision::CreateWindow { generation }
            }
            MainWindowState::Criando {
                generation,
                discard_on_complete,
                ..
            } => {
                if discard_on_complete {
                    self.state = MainWindowState::Criando {
                        generation,
                        discard_on_complete: true,
                        reopen_after_discard: true,
                    };
                    OpenDecision::QueuedReopen { generation }
                } else {
                    OpenDecision::AlreadyCreating { generation }
                }
            }
            MainWindowState::Aberta { generation } => OpenDecision::FocusExisting { generation },
            MainWindowState::Destruindo { generation, .. } => {
                // Coalesce no máximo 1 reabertura pendente.
                self.state = MainWindowState::Destruindo {
                    generation,
                    reopen_after_destroy: true,
                };
                OpenDecision::QueuedReopen { generation }
            }
        }
    }

    /// Chamado quando a construção da `WebviewWindow` concluiu.
    /// Se houve `Sair` ou fechamento durante `Criando`, descarta sem exibir (`DestroySilently`).
    pub fn on_creation_complete(&mut self, generation: u64) -> CreationCompleteDecision {
        let MainWindowState::Criando {
            generation: cur_gen,
            discard_on_complete,
            reopen_after_discard,
        } = self.state
        else {
            return CreationCompleteDecision::StaleGeneration;
        };

        if cur_gen != generation {
            return CreationCompleteDecision::StaleGeneration;
        }

        if discard_on_complete || self.shutting_down {
            let reopen = !self.shutting_down && reopen_after_discard;
            self.state = MainWindowState::Destruindo {
                generation,
                reopen_after_destroy: reopen,
            };
            CreationCompleteDecision::DestroySilently { generation }
        } else {
            self.state = MainWindowState::Aberta { generation };
            CreationCompleteDecision::ShowAndFocus { generation }
        }
    }

    /// Chamado quando a criação do WebView2 falha (ex.: Runtime ausente/corrompido).
    pub fn on_creation_failed(&mut self, generation: u64) -> CreationFailedDecision {
        let MainWindowState::Criando {
            generation: cur_gen,
            reopen_after_discard,
            ..
        } = self.state
        else {
            return CreationFailedDecision::StaleGeneration;
        };

        if cur_gen != generation {
            return CreationFailedDecision::StaleGeneration;
        }

        self.state = MainWindowState::Ausente;
        let ready_to_shutdown_engine = if self.shutting_down && !self.engine_shutdown_dispatched {
            self.engine_shutdown_dispatched = true;
            true
        } else {
            false
        };
        let should_reopen = !self.shutting_down && reopen_after_discard;
        CreationFailedDecision::ResetToAbsent {
            should_reopen,
            ready_to_shutdown_engine,
        }
    }

    /// Chamado por `send_to_tray` (sempre destrói, nunca `hide()`).
    pub fn request_send_to_tray(&mut self) -> CloseDecision {
        match self.state {
            MainWindowState::Ausente => CloseDecision::AlreadyAbsent,
            MainWindowState::Criando { generation, .. } => {
                self.state = MainWindowState::Criando {
                    generation,
                    discard_on_complete: true,
                    reopen_after_discard: false,
                };
                CloseDecision::MarkDiscardCreating { generation }
            }
            MainWindowState::Aberta { generation } => {
                self.state = MainWindowState::Destruindo {
                    generation,
                    reopen_after_destroy: false,
                };
                CloseDecision::DestroyWindowAsync { generation }
            }
            MainWindowState::Destruindo { generation, .. } => {
                self.state = MainWindowState::Destruindo {
                    generation,
                    reopen_after_destroy: false,
                };
                CloseDecision::AlreadyDestroying { generation }
            }
        }
    }

    /// Chamado pelo evento nativo `WindowEvent::CloseRequested` (botão X / Alt+F4).
    /// Marca `Destruindo` antes da destruição nativa (não previne o fechamento).
    pub fn on_native_close_requested(&mut self) -> NativeCloseDecision {
        match self.state {
            MainWindowState::Aberta { generation } => {
                self.state = MainWindowState::Destruindo {
                    generation,
                    reopen_after_destroy: false,
                };
                NativeCloseDecision::TransitionedToDestroying { generation }
            }
            MainWindowState::Criando { generation, .. } => {
                self.state = MainWindowState::Destruindo {
                    generation,
                    reopen_after_destroy: false,
                };
                NativeCloseDecision::TransitionedToDestroying { generation }
            }
            MainWindowState::Destruindo { generation, .. } => {
                NativeCloseDecision::AlreadyDestroying { generation }
            }
            MainWindowState::Ausente => NativeCloseDecision::Ignored,
        }
    }

    /// Chamado exclusivamente quando `WindowEvent::Destroyed` é confirmado pelo runtime.
    pub fn on_destroyed(&mut self, generation: Option<u64>) -> DestroyedDecision {
        let (cur_gen, reopen_flag) = match self.state {
            MainWindowState::Destruindo {
                generation: g,
                reopen_after_destroy,
            } => (g, reopen_after_destroy),
            MainWindowState::Aberta { generation: g } => (g, false),
            MainWindowState::Criando {
                generation: g,
                reopen_after_discard,
                ..
            } => (g, reopen_after_discard),
            MainWindowState::Ausente => return DestroyedDecision::StaleGeneration,
        };

        if let Some(expected) = generation {
            if expected != cur_gen {
                return DestroyedDecision::StaleGeneration;
            }
        }

        self.state = MainWindowState::Ausente;
        let ready_to_shutdown_engine = if self.shutting_down && !self.engine_shutdown_dispatched {
            self.engine_shutdown_dispatched = true;
            true
        } else {
            false
        };
        let should_reopen = !self.shutting_down && reopen_flag;

        DestroyedDecision::TransitionedToAbsent {
            invalidated_generation: cur_gen,
            should_reopen,
            ready_to_shutdown_engine,
        }
    }

    /// Inicia o encerramento voluntário (`Sair` na bandeja ou `WM_ENDSESSION`).
    /// Cancela qualquer reabertura pendente e garante que `engine.shutdown()` só rode
    /// depois de `main` chegar em `Ausente` (`Destroyed`).
    pub fn request_exit(&mut self) -> ExitDecision {
        if self.shutting_down {
            return ExitDecision::AlreadyShuttingDown;
        }
        self.shutting_down = true;
        match self.state {
            MainWindowState::Ausente => {
                self.engine_shutdown_dispatched = true;
                ExitDecision::ShutdownEngineNow
            }
            MainWindowState::Criando { generation, .. } => {
                self.state = MainWindowState::Criando {
                    generation,
                    discard_on_complete: true,
                    reopen_after_discard: false,
                };
                ExitDecision::WaitForDestroyThenShutdown {
                    generation,
                    dispatch_destroy_async: false,
                }
            }
            MainWindowState::Aberta { generation } => {
                self.state = MainWindowState::Destruindo {
                    generation,
                    reopen_after_destroy: false,
                };
                ExitDecision::WaitForDestroyThenShutdown {
                    generation,
                    dispatch_destroy_async: true,
                }
            }
            MainWindowState::Destruindo { generation, .. } => {
                self.state = MainWindowState::Destruindo {
                    generation,
                    reopen_after_destroy: false,
                };
                ExitDecision::WaitForDestroyThenShutdown {
                    generation,
                    dispatch_destroy_async: false,
                }
            }
        }
    }

    /// Cancela reaberturas pendentes reversivelmente ao receber `WM_QUERYENDSESSION`.
    pub fn prepare_for_os_session_end(&mut self) {
        match &mut self.state {
            MainWindowState::Criando {
                reopen_after_discard,
                ..
            } => {
                *reopen_after_discard = false;
            }
            MainWindowState::Destruindo {
                reopen_after_destroy,
                ..
            } => {
                *reopen_after_destroy = false;
            }
            _ => {}
        }
    }
}

/// Executa `shutdown_fn` em worker dedicado com um temporizador independente de `timeout`
/// (10 s em produção). Invoca `on_exit(0)` quando concluído no prazo ou `on_exit(1)` se o
/// temporizador vencer (garantindo que o processo jamais fique travado no shutdown).
pub fn run_shutdown_with_watchdog<FShutdown, FExit>(
    timeout: Duration,
    shutdown_fn: FShutdown,
    on_exit: FExit,
) where
    FShutdown: FnOnce() + Send + 'static,
    FExit: FnOnce(i32) + Send + 'static,
{
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let exit_fired = Arc::new(AtomicBool::new(false));
    let on_exit = Arc::new(Mutex::new(Some(on_exit)));

    // Thread watchdog independente do worker de shutdown.
    {
        let done = Arc::clone(&done);
        let exit_fired = Arc::clone(&exit_fired);
        let on_exit = Arc::clone(&on_exit);
        let _ = thread::Builder::new()
            .name("izanagi-shutdown-watchdog".to_string())
            .spawn(move || {
                let (lock, cvar) = &*done;
                let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                let deadline = std::time::Instant::now() + timeout;
                while !*finished {
                    let now = std::time::Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let (guard, _) = cvar
                        .wait_timeout(finished, deadline.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    finished = guard;
                }
                if !*finished && !exit_fired.swap(true, Ordering::AcqRel) {
                    if let Ok(mut cb) = on_exit.lock() {
                        if let Some(f) = cb.take() {
                            f(1);
                        }
                    }
                }
            });
    }

    // Worker dedicado para drenar e desligar o motor fora da UI/Tauri main thread.
    let worker_done = Arc::clone(&done);
    let worker_exit_fired = Arc::clone(&exit_fired);
    let worker_on_exit = Arc::clone(&on_exit);
    let spawn_res = thread::Builder::new()
        .name("izanagi-shutdown-worker".to_string())
        .spawn(move || {
            shutdown_fn();
            let (lock, cvar) = &*worker_done;
            if let Ok(mut finished) = lock.lock() {
                *finished = true;
                cvar.notify_all();
            }
            if !worker_exit_fired.swap(true, Ordering::AcqRel) {
                if let Ok(mut cb) = worker_on_exit.lock() {
                    if let Some(f) = cb.take() {
                        f(0);
                    }
                }
            }
        });

    if spawn_res.is_err() {
        let (lock, cvar) = &*done;
        if let Ok(mut finished) = lock.lock() {
            *finished = true;
            cvar.notify_all();
        }
        if !exit_fired.swap(true, Ordering::AcqRel) {
            if let Ok(mut cb) = on_exit.lock() {
                if let Some(f) = cb.take() {
                    f(1);
                }
            }
        }
    }
}
