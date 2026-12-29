#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use izanagi::daemon::{run_daemon, DaemonRunConfig, DEFAULT_TRAY_SAVE_LAST_SECONDS};
use izanagi::ipc::pipe::default_pipe_name;
use izanagi::logging::{init, log};
use izanagi::ui::{run_ui, UiLaunchConfig};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn print_usage() {
    eprintln!(
        "{} v{} (protocolo v{})\nUso:\n  izanagi [--daemon] [--pipe <nome>] [--db <caminho>]\n  izanagi --ui [--pipe <nome>]\n  izanagi --probe | --version | --help",
        izanagi::APP_NAME,
        env!("CARGO_PKG_VERSION"),
        izanagi::PROTOCOL_VERSION
    );
}

fn parse_flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    let daemon = args.first().is_some_and(|arg| arg == "--daemon");
    init(daemon);
    log(format!(
        "Início modo={}",
        if daemon {
            "daemon"
        } else if args.is_empty() {
            "iniciador"
        } else {
            "cliente"
        }
    ));
    if args.is_empty() {
        return launch(&[], true);
    }

    match args[0].as_str() {
        "--probe" | "--capabilities" => run_probe(),
        "--version" | "-V" => {
            println!("{} {}", izanagi::APP_NAME, env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        "--help" | "-h" => {
            print_usage();
            ExitCode::SUCCESS
        }
        "--daemon" => run_daemon_cli(&args[1..]),
        "--ui" => run_ui_cli(&args[1..]),
        "--open-ui" => launch(&args[1..], false),
        _ => {
            print_usage();
            ExitCode::FAILURE
        }
    }
}

fn run_daemon_cli(args: &[String]) -> ExitCode {
    let token = match read_capability(args) {
        Some(t) if !t.is_empty() => t,
        _ => match new_capability() {
            Ok(t) => t,
            Err(err) => {
                log(format!(
                    "Falha ao gerar token IPC via BCryptGenRandom: {err}"
                ));
                return ExitCode::FAILURE;
            }
        },
    };

    let mut cfg = DaemonRunConfig::default_with_token(token);
    cfg.bind_ui_pid = !args.iter().any(|arg| arg == "--auth-stdin");
    if let Some(pipe) = parse_flag_value(args, "--pipe") {
        cfg.pipe_name = pipe;
    }
    if let Some(db) = parse_flag_value(args, "--db") {
        cfg.db_path = Some(PathBuf::from(db));
    }

    match run_daemon(cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log(format!("Erro no modo --daemon: {err}"));
            eprintln!("Erro no modo --daemon: {err}");
            ExitCode::FAILURE
        }
    }
}

fn new_capability() -> Result<String, izanagi::CaptureError> {
    let mut bytes = [0u8; 32];
    izanagi::fill_secure_random(&mut bytes)?;
    Ok(izanagi::media::bytes_to_hex(&bytes))
}

fn run_ui_cli(args: &[String]) -> ExitCode {
    let pipe_name = parse_flag_value(args, "--pipe").unwrap_or_else(default_pipe_name);
    let Some(auth_token) = read_capability(args) else {
        if args
            .iter()
            .any(|s| s == "--auth-handle" || s == "--auth-stdin")
        {
            log("Falha na leitura da capacidade IPC herdada");
            return ExitCode::FAILURE;
        }
        return launch(args, !args.iter().any(|s| s == "--pipe"));
    };
    let daemon_pid = parse_flag_value(args, "--daemon-pid")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);

    let cfg = UiLaunchConfig {
        pipe_name,
        auth_token,
        daemon_pid,
        default_save_last_seconds: DEFAULT_TRAY_SAVE_LAST_SECONDS,
    };

    show(cfg)
}

fn show(cfg: UiLaunchConfig) -> ExitCode {
    match run_ui(cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            log(format!("Erro no modo --ui: {err}"));
            eprintln!("Erro no modo --ui: {err}");
            ExitCode::FAILURE
        }
    }
}

fn read_capability(args: &[String]) -> Option<String> {
    use std::io::Read;
    let mut token = String::new();
    if args.iter().any(|s| s == "--auth-stdin") {
        std::io::stdin().take(257).read_to_string(&mut token).ok()?;
    } else {
        #[cfg(windows)]
        {
            use std::os::windows::io::FromRawHandle;
            let raw = parse_flag_value(args, "--auth-handle")?
                .parse::<usize>()
                .ok()?;
            if raw == 0 || raw == usize::MAX {
                return None;
            }
            let pipe = unsafe { std::io::PipeReader::from_raw_handle(raw as _) };
            pipe.take(257).read_to_string(&mut token).ok()?;
        }
    }
    (!token.is_empty() && token.len() <= 256).then_some(token)
}

fn launch(args: &[String], start_daemon: bool) -> ExitCode {
    let pipe_name = parse_flag_value(args, "--pipe").unwrap_or_else(default_pipe_name);
    let mut client = izanagi::ui::launcher_client(&pipe_name);
    if start_daemon && client.is_err() {
        let child = std::env::current_exe().and_then(|exe| {
            let mut cmd = std::process::Command::new(exe);
            cmd.arg("--daemon").arg("--pipe").arg(&pipe_name);
            if let Some(db) = parse_flag_value(args, "--db") {
                cmd.arg("--db").arg(db);
            }
            cmd.spawn()
        });
        match child {
            Ok(mut daemon) => {
                log(format!("Daemon iniciado pid={}", daemon.id()));
                let until = std::time::Instant::now() + Duration::from_secs(2);
                while client.is_err() && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(80));
                    client = izanagi::ui::launcher_client(&pipe_name);
                    if let Ok(Some(_)) = daemon.try_wait() {
                        break;
                    }
                }
            }
            Err(err) => log(format!("Erro ao iniciar daemon: {err}")),
        }
    }
    match client.and_then(izanagi::ui::request_window) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log(format!("UI desconectada: {e}"));
            show(UiLaunchConfig {
                pipe_name,
                auth_token: String::new(),
                daemon_pid: 0,
                default_save_last_seconds: DEFAULT_TRAY_SAVE_LAST_SECONDS,
            })
        }
    }
}

fn run_probe() -> ExitCode {
    let caps = izanagi::probe_capabilities();
    match serde_json::to_string_pretty(&caps) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Falha ao serializar capacidades: {err}");
            ExitCode::FAILURE
        }
    }
}
