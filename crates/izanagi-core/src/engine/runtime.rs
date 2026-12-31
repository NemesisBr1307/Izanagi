use super::export_ops::{execute_queued_export_job, SuggestedGameInfo};
use super::foreground;
use super::recording::{Recording, Storage};
use super::*;
use crate::{
    audio::{microphone::ActiveMicTelemetry, AudioCaptureMode},
    detect::{
        classify_geometry, exe_basename, DetectionDecision, ForegroundWindowSnapshot,
        ModuleProbeStatus, VetoReason,
    },
    media::remux::MultiRunStrategy,
    store::*,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fs, thread};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Opções de inicialização do armazenamento local do runtime Windows (`daemon.lock`, `config.json`, `index.sqlite`).
#[derive(Debug, Clone, Default)]
pub struct RuntimeBootOptions {
    pub db_path: Option<PathBuf>,
}

/// Ponte de controle desacoplada entre o loop nativo Windows (captura/exportação) e o host
/// (seja o `IpcRouter` legado ou a fachada `IzanagiEngine`), eliminando dependências reversas.
pub trait RuntimeControlBridge: Send + Sync {
    fn allow_exit_flag(&self) -> Arc<AtomicBool>;
    fn storage_binding(&self) -> Option<(u64, PathBuf, ManagedBufferRoot)>;
    fn controls(&self, revision: u64) -> (bool, Option<AppConfig>, Vec<(u32, i64)>);
    fn take_pending_game_confirmations(&self) -> Vec<(String, String)>;
    fn recording_event(&self, event: super::CoreEvent);
    fn remember_game(&self, identity: &crate::detect::GameIdentity);
    fn expire_idle_mic_test(&self);
    fn purge_expired_plans(&self) -> Result<usize>;
    fn set_capture_diagnostic(&self, diagnostic: Option<String>);
    fn capture_diagnostic(&self) -> Option<String>;
    fn set_active_session_info(&self, game_name: Option<String>, state: Option<String>);
    fn set_detection_feedback(
        &self,
        foreground_exe: Option<String>,
        detection_status: Option<String>,
    );
    fn set_pending_suggested_game(&self, suggestion: Option<SuggestedGameInfo>);
    fn set_free_volume_bytes(&self, bytes: u64);
    fn active_mic_telemetry(&self) -> Arc<ActiveMicTelemetry>;
    fn claim_export(&self) -> std::result::Result<Option<(i64, Arc<AtomicBool>)>, StoreError>;
    fn finish_export(&self);
}

pub struct Boot {
    pub config: AppConfig,
    pub home: PathBuf,
    pub db: PathBuf,
    pub root: ManagedBufferRoot,
    pub file: PathBuf,
    pub index: StoreIndex,
    pub lock: fs::File,
}

pub fn boot(opts: &RuntimeBootOptions) -> Result<Boot> {
    use std::os::windows::fs::OpenOptionsExt;
    let home = match opts.db_path.as_ref() {
        Some(path) => std::path::absolute(path)?
            .parent()
            .ok_or("índice inválido")?
            .to_owned(),
        None => PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA ausente")?)
            .join("Izanagi"),
    };
    fs::create_dir_all(&home)?;
    // Lock exclusivo antes da recuperação, inclusive durante uma segunda abertura.
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(home.join("daemon.lock"))?;
    let file = home.join("config.json");
    let config = if file.try_exists()? {
        AppConfig::load_from_file(&file)?
    } else {
        let mut c = AppConfig::default();
        if opts.db_path.is_some() {
            c.buffer_root = home.join("Buffer");
            c.export_root = home.join("Clips");
        }
        c.save_atomic(&file)?;
        c
    };
    config.validate()?;
    fs::create_dir_all(&config.export_root)?;
    let root = ManagedBufferRoot::configured(&config.buffer_root, Some(&home))?;
    let db = opts
        .db_path
        .clone()
        .unwrap_or_else(|| root.dir().join("index.sqlite"));
    drop(StoreIndex::open(&db)?);
    recover_store(
        &db,
        &root,
        &RecoveryOptions::for_boot(SystemClock::new().now_utc_ms())
            .with_export_root(config.export_root.clone()),
    )?;
    let index = StoreIndex::open(&db)?;
    crate::logging::log(format!(
        "Boot concluído: rev={} buffer_root={} export_root={} auto_record={} strict_mode={} allowlist={} blocklist={}",
        config.revision,
        config.buffer_root.display(),
        config.export_root.display(),
        config.auto_record_on_start,
        config.strict_mode,
        config.allowlist.len(),
        config.blocklist.len()
    ));
    Ok(Boot {
        config,
        home,
        db,
        root,
        file,
        index,
        lock,
    })
}

pub fn exports(
    mut index: StoreIndex,
    mut root: ManagedBufferRoot,
    router: Arc<dyn RuntimeControlBridge>,
) {
    let clock = SystemClock::new();
    let mut storage_gen = router.storage_binding().map(|(g, _, _)| g).unwrap_or(0);
    while !router.allow_exit_flag().load(Ordering::Acquire) {
        if let Some((gen, new_db, new_root)) = router.storage_binding() {
            if gen != storage_gen {
                let _ = index.checkpoint_passive();
                match StoreIndex::open(&new_db) {
                    Ok(new_index) => {
                        index = new_index;
                        root = new_root;
                        storage_gen = gen;
                        crate::logging::log(format!(
                            "Worker de exportação alternado para buffer={} (gen={gen})",
                            root.dir().display()
                        ));
                    }
                    Err(err) => {
                        crate::logging::log(format!(
                            "Falha ao alternar índice no worker de exportação: {err}"
                        ));
                    }
                }
            }
        }
        match router.claim_export() {
            Ok(Some((id, flag))) => {
                let split_explicit = index
                    .get_export(id)
                    .ok()
                    .flatten()
                    .and_then(|e| e.plan_id)
                    .is_some_and(|p| p.starts_with("split-"));
                let strategy = if split_explicit {
                    MultiRunStrategy::SplitByRunNo
                } else {
                    MultiRunStrategy::CompactWithElst
                };
                if let Err(e) = execute_queued_export_job(
                    &mut index,
                    &root,
                    id,
                    strategy,
                    Some(&flag),
                    clock.now_utc_ms(),
                ) {
                    let _ = index.transition_export_state(
                        id,
                        ExportDbState::Failed,
                        clock.now_utc_ms(),
                        Some("remux_failed"),
                    );
                    crate::logging::log(format!("Exportação {id} falhou: {e}"));
                }
                router.finish_export();
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                crate::logging::log(format!("Erro na fila de exportação: {e}"));
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() }
    }
}

fn format_probe_summary(probe: &ModuleProbeStatus) -> String {
    match probe {
        ModuleProbeStatus::Loaded(list) if list.is_empty() => "Loaded(nenhuma_dll_grafica)".into(),
        ModuleProbeStatus::Loaded(list) => format!("Loaded({})", list.join(",")),
        ModuleProbeStatus::AccessDenied => "AccessDenied".into(),
        ModuleProbeStatus::PartialSnapshot => "PartialSnapshot".into(),
        ModuleProbeStatus::Unavailable => "Unavailable".into(),
    }
}

fn format_decision_tag(decision: &DetectionDecision) -> String {
    match decision {
        DetectionDecision::Authorized { source, .. } => format!("Authorized({source:?})"),
        DetectionDecision::SuggestConfirmation {
            has_graphics_dll,
            has_audio_activity,
            module_probe_neutral,
            ..
        } => format!(
            "SuggestConfirmation(gfx={has_graphics_dll},audio={has_audio_activity},neutral={module_probe_neutral})"
        ),
        DetectionDecision::Rejected(reason) => format!("Rejected({reason:?})"),
    }
}

fn format_ui_detection_status(
    actor: &DaemonActor,
    snapshot: Option<&ForegroundWindowSnapshot>,
    decision: Option<&DetectionDecision>,
) -> (Option<String>, String) {
    let fg_exe = snapshot
        .and_then(|s| s.persistent_identity.as_ref())
        .map(|id| exe_basename(&id.exe_key).to_string())
        .filter(|s| !s.is_empty());

    if matches!(actor.state(), DaemonState::Disarmed) {
        return (fg_exe, "Captura pausada manualmente".into());
    }
    if let Some(active) = actor.active_session() {
        let is_focused = snapshot.is_some_and(|s| s.runtime.same_window(&active.runtime));
        let status = if is_focused {
            format!("Gravando: {}", active.identity.display_name)
        } else {
            format!(
                "Gravando (em segundo plano): {}",
                active.identity.display_name
            )
        };
        return (fg_exe, status);
    }
    if let Some(paused) = actor.paused_session() {
        let status = match paused.pause_reason {
            PauseReason::Minimized => {
                format!("Pausado (jogo minimizado): {}", paused.identity.display_name)
            }
            PauseReason::FocusLost => {
                format!("Aguardando foco: {}", paused.identity.display_name)
            }
            PauseReason::ScreenLocked => {
                format!("Pausado (tela bloqueada): {}", paused.identity.display_name)
            }
            PauseReason::SystemSuspended => {
                format!("Pausado (sistema suspenso): {}", paused.identity.display_name)
            }
            _ => format!("Pausado: {}", paused.identity.display_name),
        };
        return (fg_exe, status);
    }
    if let DaemonState::Candidate(cand) = actor.state() {
        return (
            fg_exe,
            format!("Confirmando janela: {}", cand.identity.display_name),
        );
    }

    let status = match decision {
        Some(DetectionDecision::SuggestConfirmation { identity, .. }) => format!(
            "Jogo detectado (aguardando confirmação): {}",
            identity.display_name
        ),
        Some(DetectionDecision::Rejected(VetoReason::StrictModeOnlyAllowlist)) => {
            if let Some(exe) = &fg_exe {
                format!("Ignorado (fora da allowlist): {exe}")
            } else {
                "Ignorado (fora da allowlist)".into()
            }
        }
        Some(DetectionDecision::Rejected(VetoReason::Blocklisted)) => {
            if let Some(exe) = &fg_exe {
                format!("Bloqueado pela blocklist: {exe}")
            } else {
                "Bloqueado pela blocklist".into()
            }
        }
        Some(DetectionDecision::Rejected(VetoReason::InsufficientEvidence)) => {
            if let Some(exe) = &fg_exe {
                format!("Aguardando jogo (em foco: {exe})")
            } else {
                "Aguardando jogo".into()
            }
        }
        _ => "Aguardando jogo".into(),
    };

    (fg_exe, status)
}

pub fn record(
    index: StoreIndex,
    root: ManagedBufferRoot,
    router: Arc<dyn RuntimeControlBridge>,
    cfg: AppConfig,
    mode: AudioCaptureMode,
) -> Result<()> {
    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
    }
    let _apartment = Apartment;
    unsafe {
        use windows::Win32::UI::HiDpi::*;
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let clock = Arc::new(SystemClock::new());
    let mut db = Storage {
        index,
        root,
        fifo: RetentionEngine::new(clock.clone(), Arc::new(OsVolumeSpaceProvider)),
        clock: clock.clone(),
        control: router.clone(),
    };
    let mut storage_gen = router.storage_binding().map(|(g, _, _)| g).unwrap_or(0);
    let mut actor = DaemonActor::new(clock.clone(), cfg)?;
    actor.seed_next_session_id(db.index.max_session_id().unwrap_or(0).saturating_add(1));
    let mut rec: Option<Recording> = None;
    let mut next = Instant::now();
    let mut maintenance = Instant::now();
    let mut waits = std::collections::HashMap::new();
    let mut retry = Instant::now();
    let mut previous = 0u64;
    let mut last_logged_detection: Option<(String, String)> = None;
    let mut last_armed_logged: Option<bool> = None;
    let mut diag_auto_clear = super::CaptureDiagnosticAutoClear::default();

    while !router.allow_exit_flag().load(Ordering::Acquire) {
        let (armed, config, saves) = router.controls(actor.config().revision);
        if last_armed_logged != Some(armed) {
            last_armed_logged = Some(armed);
            crate::logging::log(format!(
                "Detecção: estado armado={armed} (rev={})",
                actor.config().revision
            ));
        }

        for (secs, qpc) in saves {
            let mut effects = vec![];
            actor.handle_save_last_requested(
                secs as u64 * 1000,
                crate::generate_request_key_hex()?,
                qpc,
                &mut effects,
            );
            let saved = match (&mut rec, effects.pop()) {
                (Some(r), Some(effect)) if r.has_open_media() => r.save(&mut db, effect),
                _ => super::export_ops::save_sealed_history(
                    &mut db.index, actor.config(), secs, clock.now_utc_ms(),
                ).map(|_| ()).map_err(Into::into),
            };
            if let Err(err) = saved {
                router.set_capture_diagnostic(Some(err.to_string()));
            }
        }

        let storage_changed = router
            .storage_binding()
            .is_some_and(|(gen, _, _)| gen != storage_gen);
        let config_affects_media = config
            .as_ref()
            .is_some_and(|c| storage_changed || actor.config().affects_active_media_pipeline(c));

        if !armed || config_affects_media {
            if let Some(r) = rec.take() {
                if let Err(e) = r.close(&mut db) {
                    router.set_capture_diagnostic(Some(e.to_string()));
                }
            }
            if !matches!(actor.state(), DaemonState::Disarmed) {
                actor.handle(DaemonEvent::Disarm);
                router.set_active_session_info(None, Some("disarmed".into()));
            }
            if !armed {
                router.set_detection_feedback(None, Some("Captura pausada manualmente".into()));
                router.set_pending_suggested_game(None);
                last_logged_detection = None;
            }
        }

        if let Some(c) = config {
            if let Err(err) = fs::create_dir_all(&c.export_root) {
                let msg = format!(
                    "Falha ao preparar pasta de exports ({}): {err}",
                    c.export_root.display()
                );
                crate::logging::log(msg.clone());
                router.set_capture_diagnostic(Some(msg));
            }

            if !config_affects_media {
                actor.update_config_preserving_session(c.clone())?;
                if let Some(r) = &mut rec {
                    r.update_non_media_config(c.clone());
                }
                crate::logging::log(format!(
                    "Worker de gravação aplicou configuração a quente (sessão/run preservados): rev={} buffer_root={} allowlist={} blocklist={} strict_mode={} pause_minimized={} pause_focus_loss={}",
                    c.revision,
                    c.buffer_root.display(),
                    c.allowlist.len(),
                    c.blocklist.len(),
                    c.strict_mode,
                    c.pause_when_minimized,
                    c.pause_on_focus_loss
                ));
                next = Instant::now();
            } else {
                if let Some((gen, new_db, new_root)) = router.storage_binding() {
                    if gen != storage_gen {
                        let _ = db.index.checkpoint_passive();
                        match StoreIndex::open(&new_db) {
                            Ok(new_index) => {
                                db.index = new_index;
                                db.root = new_root;
                                storage_gen = gen;
                                waits.clear();
                                crate::logging::log(format!(
                                    "Worker de gravação alternado para novo buffer={} (gen={gen})",
                                    db.root.dir().display()
                                ));
                            }
                            Err(err) => {
                                let msg = format!(
                                    "Falha ao abrir índice no novo buffer ({}): {err}",
                                    new_db.display()
                                );
                                crate::logging::log(msg.clone());
                                router.set_capture_diagnostic(Some(msg));
                            }
                        }
                    }
                }
                let next_sid = actor
                    .next_session_id()
                    .max(db.index.max_session_id().unwrap_or(0).saturating_add(1));
                crate::logging::log(format!(
                    "Worker de gravação recarregou configuração de mídia rev={} buffer_root={} allowlist={} blocklist={} strict_mode={} next_session_id={next_sid}",
                    c.revision,
                    c.buffer_root.display(),
                    c.allowlist.len(),
                    c.blocklist.len(),
                    c.strict_mode
                ));
                actor = DaemonActor::new(clock.clone(), c)?;
                actor.seed_next_session_id(next_sid);
                last_logged_detection = None;
                next = Instant::now();
            }
        }

        for (exe_key, display_name) in router.take_pending_game_confirmations() {
            let _ = actor.handle(DaemonEvent::ConfirmUnknownGame {
                exe_key,
                display_name,
            });
            next = Instant::now();
        }

        if Instant::now() >= maintenance {
            maintenance = Instant::now() + Duration::from_secs(1);
            router.expire_idle_mic_test();
            let _ = router.purge_expired_plans()?;
            if let Err(e) = db.reconcile_tails(&mut waits) {
                router.set_capture_diagnostic(Some(e.to_string()));
            }
            // FIFO só reserva espaço ao iniciar/publicar mídia. Boot ocioso
            // não pode expirar o histórico por tempo de máquina desligada.
        }

        if !armed || Instant::now() < retry {
            thread::sleep(Duration::from_millis(35));
            continue;
        }

        if matches!(actor.state(), DaemonState::Disarmed) {
            actor.handle(DaemonEvent::Arm);
            next = Instant::now();
        }

        let result = (|| -> Result<()> {
            let hwnd = foreground::current();
            if foreground::changed() || hwnd != previous || Instant::now() >= next {
                previous = hwnd;
                let tracked = actor
                    .active_session()
                    .map(|s| &s.runtime)
                    .or_else(|| actor.paused_session().map(|s| &s.runtime));
                let alive = tracked.is_none_or(foreground::alive);
                let snap = foreground::snapshot();
                let eval_decision = snap.as_ref().map(|s| actor.rules().evaluate(s));

                if let (Some(s), Some(decision)) = (snap.as_ref(), eval_decision.as_ref()) {
                    let full_key = s
                        .persistent_identity
                        .as_ref()
                        .map(|id| id.exe_key.clone())
                        .unwrap_or_else(|| "<desconhecido>".into());
                    let decision_tag = format_decision_tag(decision);
                    let log_key = (full_key.clone(), decision_tag.clone());
                    if last_logged_detection.as_ref() != Some(&log_key) {
                        let base = exe_basename(&full_key);
                        let geom = classify_geometry(s.window_rect, s.monitor);
                        let probe_str = format_probe_summary(&s.module_probe);
                        crate::logging::log(format!(
                            "Detecção: foco exe={base} path={full_key} geom={geom:?} probe={probe_str} audio={} -> {decision_tag}",
                            s.has_audio_activity
                        ));
                        last_logged_detection = Some(log_key);
                    }
                } else if snap.is_none() {
                    let log_key = ("<sem_foco>".to_string(), "None".to_string());
                    if last_logged_detection.as_ref() != Some(&log_key) {
                        crate::logging::log("Detecção: nenhuma janela elegível em foco");
                        last_logged_detection = Some(log_key);
                    }
                }

                let events = actor.handle(DaemonEvent::Reconcile {
                    foreground: snap.clone(),
                    tracked_process_alive: alive,
                    readiness: CaptureReadiness::all_ready(),
                });
                for event in events {
                    match event {
                        ActorEffect::SealSafeSegment { .. } => {
                            if let Some(r) = &mut rec {
                                r.pause(&mut db)?;
                            }
                        }
                        ActorEffect::CloseSession { .. } => {
                            if let Some(r) = rec.take() {
                                r.close(&mut db)?;
                            }
                        }
                        ActorEffect::StartSession { .. } | ActorEffect::ResumeSession { .. } => {
                            let s = actor.active_session().ok_or("sessão ausente")?.clone();
                            crate::logging::log(format!(
                                "Captura iniciada/retomada: {} (exe={}, session={}, run={})",
                                s.identity.display_name,
                                s.identity.exe_key,
                                s.session_id,
                                s.run_no
                            ));
                            let r = rec.get_or_insert_with(|| {
                                Recording::new(s.clone(), actor.config().clone())
                            });
                            let automatic =
                                s.source == crate::detect::AuthorizationSource::Automatic;
                            let identity = s.identity.clone();
                            r.start(s, &mut db, mode.clone())?;
                            if automatic {
                                router.remember_game(&identity);
                            }
                            router.set_pending_suggested_game(None);
                            router.set_capture_diagnostic(None);
                        }
                        ActorEffect::SuggestUnknownGame {
                            identity,
                            has_graphics_dll,
                            has_audio_activity,
                            ..
                        } => {
                            crate::logging::log(format!(
                                "Detecção: jogo inédito em tela cheia sugerido para confirmação na UI: {} ({})",
                                identity.display_name, identity.exe_key
                            ));
                            router.set_pending_suggested_game(Some(SuggestedGameInfo {
                                exe_key: identity.exe_key,
                                display_name: identity.display_name,
                                has_graphics_dll,
                                has_audio_activity,
                            }));
                        }
                        _ => {}
                    }
                }

                let name = actor
                    .active_session()
                    .map(|s| s.identity.display_name.clone())
                    .or_else(|| {
                        actor
                            .paused_session()
                            .map(|s| s.identity.display_name.clone())
                    });
                router.set_active_session_info(name, Some(actor.state().label().into()));
                let (fg_exe, det_status) =
                    format_ui_detection_status(&actor, snap.as_ref(), eval_decision.as_ref());
                router.set_detection_feedback(fg_exe, Some(det_status));

                next = Instant::now()
                    + Duration::from_millis(
                        if matches!(
                            actor.state(),
                            DaemonState::Candidate(_) | DaemonState::Paused(_)
                        ) {
                            150
                        } else {
                            1000
                        },
                    );
            }
            if let Some(active) = actor.active_session().cloned() {
                if !foreground::is_window_valid(active.runtime.hwnd) {
                    return Err(super::recording::WindowInterrupted.into());
                }
                if actor.config().pause_when_minimized && foreground::is_minimized(active.runtime.hwnd)
                {
                    let min_events = actor.handle(DaemonEvent::TrackedWindowMinimized);
                    for ev in min_events {
                        if let ActorEffect::SealSafeSegment { .. } = ev {
                            if let Some(r) = &mut rec {
                                r.pause(&mut db)?;
                            }
                        }
                    }
                    let name = actor
                        .paused_session()
                        .map(|p| p.identity.display_name.clone());
                    router.set_active_session_info(name, Some(actor.state().label().into()));
                    let (fg_exe, det_status) = format_ui_detection_status(&actor, None, None);
                    router.set_detection_feedback(fg_exe, Some(det_status));
                } else if let Some(r) = &mut rec {
                    let can_tick = foreground::current() == active.runtime.hwnd
                        || (!actor.config().pause_on_focus_loss
                            && !foreground::is_minimized(active.runtime.hwnd)
                            && foreground::is_window_valid(active.runtime.hwnd));
                    if can_tick && r.tick(&mut db)? && active.awaiting_idr {
                        actor.handle(DaemonEvent::FirstIdrConfirmed {
                            generation: active.generation,
                        });
                    }
                    if can_tick
                        && diag_auto_clear.observe_healthy_tick(
                            router.capture_diagnostic().is_some(),
                            true,
                            Instant::now(),
                        )
                    {
                        crate::logging::log(
                            "Diagnóstico transitório de captura limpo automaticamente após captura estável",
                        );
                        router.set_capture_diagnostic(None);
                    }
                }
            } else {
                diag_auto_clear.reset();
            }
            Ok(())
        })();
        if let Err(e) = result {
            diag_auto_clear.reset();
            crate::logging::log(format!("Erro no loop de captura/detecção: {e}"));
            router.set_capture_diagnostic(Some(e.to_string()));
            if e.is::<super::recording::WindowInterrupted>() && actor.active_session().is_some() {
                actor.handle(DaemonEvent::SourceLost);
                if let Some(r) = &mut rec {
                    if r.pause(&mut db).is_ok() {
                        let name = actor.paused_session().map(|s| s.identity.display_name.clone());
                        router.set_active_session_info(name, Some(actor.state().label().into()));
                        retry = Instant::now() + Duration::from_millis(750);
                        next = retry;
                        continue;
                    }
                }
            }
            if let Some(r) = rec.take() {
                let _ = r.close(&mut db);
            }
            actor.handle(DaemonEvent::Disarm);
            router.set_active_session_info(None, Some("fault".into()));
            retry = Instant::now() + Duration::from_secs(2);
        }
        thread::sleep(Duration::from_millis(if actor.active_session().is_some() {
            3
        } else {
            30
        }));
    }
    if let Some(r) = rec {
        r.close(&mut db)?;
    }
    db.index.checkpoint_passive()?;
    Ok(())
}
