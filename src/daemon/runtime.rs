use super::recording::{Recording, Storage};
use super::*;
use crate::{
    audio::AudioCaptureMode, ipc::protocol::execute_queued_export_job,
    media::remux::MultiRunStrategy, store::*,
};
use std::{fs, sync::atomic::Ordering, thread, time::Instant};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(super) struct Boot {
    pub config: AppConfig,
    pub db: PathBuf,
    pub root: ManagedBufferRoot,
    pub file: PathBuf,
    pub index: StoreIndex,
    pub lock: fs::File,
}
pub(super) fn boot(opts: &DaemonRunConfig) -> Result<Boot> {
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
    let pointer = home.join("buffer-id");
    let root = if pointer.try_exists()? {
        let id = fs::read_to_string(&pointer)?;
        if id.len() > 64 || id.is_empty() || !id.bytes().all(|v| v.is_ascii_hexdigit() || v == b'-')
        {
            return Err("identificador de buffer inválido".into());
        }
        let dir = config.buffer_root.join(BUFFER_SUBDIR).join(id.trim());
        if dir.try_exists()? {
            ManagedBufferRoot::open_existing(&dir)?
        } else {
            ManagedBufferRoot::initialize(&config.buffer_root, Some(id.trim()))?
        }
    } else {
        let root = ManagedBufferRoot::initialize(&config.buffer_root, None)?;
        fs::write(pointer, &root.marker().buffer_uuid)?;
        root
    };
    let db = opts
        .db_path
        .clone()
        .unwrap_or_else(|| root.dir().join("index.sqlite"));
    drop(StoreIndex::open(&db)?);
    recover_store(
        &db,
        &root,
        &RecoveryOptions::new(SystemClock::new().now_utc_ms())
            .with_export_root(config.export_root.clone()),
    )?;
    let index = StoreIndex::open(&db)?;
    Ok(Boot {
        config,
        db,
        root,
        file,
        index,
        lock,
    })
}

pub(super) fn exports(mut index: StoreIndex, root: ManagedBufferRoot, router: Arc<IpcRouter>) {
    let clock = SystemClock::new();
    while !router.allow_exit_flag().load(Ordering::Acquire) {
        match router.claim_export() {
            Ok(Some((id, flag))) => {
                let compact = index
                    .get_export(id)
                    .ok()
                    .flatten()
                    .and_then(|e| e.plan_id)
                    .is_some_and(|p| !p.starts_with("split-"));
                let strategy = if compact {
                    MultiRunStrategy::CompactWithElst
                } else {
                    MultiRunStrategy::SplitByRunNo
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
                    eprintln!("Exportação {id}: {e}");
                }
                router.finish_export();
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                eprintln!("fila: {e}");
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

pub(super) fn record(
    index: StoreIndex,
    root: ManagedBufferRoot,
    router: Arc<IpcRouter>,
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
        router: router.clone(),
    };
    let mut actor = DaemonActor::new(clock.clone(), cfg)?;
    let mut rec: Option<Recording> = None;
    let mut next = Instant::now();
    let mut maintenance = Instant::now();
    let mut waits = std::collections::HashMap::new();
    let mut retry = Instant::now();
    let mut previous = 0;
    while !router.allow_exit_flag().load(Ordering::Acquire) {
        let (armed, config, saves) = router.controls(actor.config().revision);
        for (secs, qpc) in saves {
            let mut effects = vec![];
            actor.handle_save_last_requested(
                secs as u64 * 1000,
                crate::generate_request_key_hex()?,
                qpc,
                &mut effects,
            );
            if let (Some(r), Some(effect)) = (&mut rec, effects.pop()) {
                if let Err(e) = r.save(&mut db, effect) {
                    router.set_capture_diagnostic(Some(e.to_string()));
                }
            } else {
                router.set_capture_diagnostic(Some("SaveLast sem sessão disponível".into()));
            }
        }
        if !armed || config.is_some() {
            if let Some(r) = rec.take() {
                if let Err(e) = r.close(&mut db) {
                    router.set_capture_diagnostic(Some(e.to_string()));
                }
            }
            if !matches!(actor.state(), DaemonState::Disarmed) {
                actor.handle(DaemonEvent::Disarm);
                router.set_active_session_info(None, Some("disarmed".into()));
            }
        }
        if let Some(mut c) = config {
            if c.buffer_root != actor.config().buffer_root {
                router.set_capture_diagnostic(Some(
                    "Reinicie o daemon para mudar a pasta do buffer".into(),
                ));
                c.buffer_root = actor.config().buffer_root.clone();
            }
            fs::create_dir_all(&c.export_root)?;
            actor = DaemonActor::new(clock.clone(), c)?;
        }
        if Instant::now() >= maintenance {
            maintenance = Instant::now() + Duration::from_secs(1);
            router.with_store(|i, p| p.purge_expired_plans(i))??;
            if let Err(e) = db.reconcile_tails(&mut waits) {
                router.set_capture_diagnostic(Some(e.to_string()));
            }
            if let Err(e) = db.reserve(actor.config(), 0) {
                router.set_capture_diagnostic(Some(e.to_string()));
            }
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
                let events = actor.handle(DaemonEvent::Reconcile {
                    foreground: foreground::snapshot(),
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
                            let r = rec.get_or_insert_with(|| {
                                Recording::new(s.clone(), actor.config().clone())
                            });
                            r.start(s, &mut db, mode.clone())?;
                            router.set_capture_diagnostic(None);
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
            if let (Some(r), Some(s)) = (&mut rec, actor.active_session()) {
                if foreground::current() == s.runtime.hwnd && r.tick(&mut db)? && s.awaiting_idr {
                    actor.handle(DaemonEvent::FirstIdrConfirmed {
                        generation: s.generation,
                    });
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            router.set_capture_diagnostic(Some(e.to_string()));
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
