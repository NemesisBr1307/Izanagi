use std::{fs, io::Write, sync::OnceLock, time::SystemTime};
static LOG: OnceLock<std::path::PathBuf> = OnceLock::new();

pub fn init(daemon: bool) {
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Izanagi")
        .join("logs");
    let _ = fs::create_dir_all(&dir);
    let path = dir.join(if daemon { "daemon.log" } else { "ui.log" });
    if path.metadata().is_ok_and(|m| m.len() > 4 * 1024 * 1024) {
        let _ = fs::rename(&path, path.with_extension("log.old"));
    }
    let _ = LOG.set(path);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log(format!(
            "panic: {info}\n{}",
            std::backtrace::Backtrace::force_capture()
        ));
        previous(info)
    }));
}

pub fn log(msg: impl std::fmt::Display) {
    let Some(path) = LOG.get() else { return };
    let ts = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let line = format!("{ts} pid={} {msg}\r\n", std::process::id());
    if let Ok(mut file) = fs::OpenOptions::new().append(true).create(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    } else {
        eprint!("{line}");
    }
}
