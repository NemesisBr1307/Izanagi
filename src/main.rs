#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use izanagi::daemon::{run_daemon, DaemonRunConfig, DEFAULT_TRAY_SAVE_LAST_SECONDS};
use izanagi::ipc::pipe::{default_pipe_name, NamedPipeClient};
use izanagi::ui::{run_ui, UiLaunchConfig};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

fn print_usage() {
    eprintln!(
        "{} v{} (protocolo v{})\nUso:\n  izanagi [--probe]\n  izanagi --daemon [--pipe <nome>] [--token <hex>] [--db <caminho>]\n  izanagi --ui [--pipe <nome>] [--token <hex>] [--daemon-pid <pid>]\n  izanagi --open-ui --pipe <nome> --token <hex> [--daemon-pid <pid>]\n  izanagi --version\n  izanagi --help",
        izanagi::APP_NAME,
        env!("CARGO_PKG_VERSION"),
        izanagi::PROTOCOL_VERSION
    );
}

fn parse_flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.is_empty() {
        return run_probe();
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
        "--open-ui" => run_open_ui_cli(&args[1..]),
        _ => {
            print_usage();
            ExitCode::FAILURE
        }
    }
}

fn run_daemon_cli(args: &[String]) -> ExitCode {
    let token = match parse_flag_value(args, "--token") {
        Some(t) if !t.is_empty() => t,
        _ => match izanagi::generate_request_key_hex() {
            Ok(t) => t,
            Err(err) => {
                eprintln!("Falha ao gerar token IPC via BCryptGenRandom: {err}");
                return ExitCode::FAILURE;
            }
        },
    };

    let mut cfg = DaemonRunConfig::default_with_token(token);
    if let Some(pipe) = parse_flag_value(args, "--pipe") {
        cfg.pipe_name = pipe;
    }
    if let Some(db) = parse_flag_value(args, "--db") {
        cfg.db_path = Some(PathBuf::from(db));
    }

    match run_daemon(cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Erro no modo --daemon: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_ui_cli(args: &[String]) -> ExitCode {
    let pipe_name = parse_flag_value(args, "--pipe").unwrap_or_else(default_pipe_name);
    let auth_token = parse_flag_value(args, "--token").unwrap_or_default();
    let daemon_pid = parse_flag_value(args, "--daemon-pid")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);

    let cfg = UiLaunchConfig {
        pipe_name,
        auth_token,
        daemon_pid,
        default_save_last_seconds: DEFAULT_TRAY_SAVE_LAST_SECONDS,
    };

    match run_ui(cfg) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Erro no modo --ui: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_open_ui_cli(args: &[String]) -> ExitCode {
    let pipe_name = parse_flag_value(args, "--pipe").unwrap_or_else(default_pipe_name);
    let Some(auth_token) = parse_flag_value(args, "--token") else {
        eprintln!("--open-ui exige --token <hex>");
        return ExitCode::FAILURE;
    };

    let mut client =
        match NamedPipeClient::connect_and_authenticate(&pipe_name, &auth_token, Duration::from_secs(2)) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("Falha ao conectar no daemon via Named Pipe: {err}");
                return ExitCode::FAILURE;
            }
        };

    let daemon_pid = parse_flag_value(args, "--daemon-pid")
        .and_then(|v| v.parse::<u32>().ok())
        .or_else(|| client.daemon_pid())
        .unwrap_or(0);

    match client.open_ui_with_foreground_handoff(daemon_pid) {
        Ok(resp) if resp.error_code().is_none() => ExitCode::SUCCESS,
        Ok(resp) => {
            eprintln!("Daemon recusou OpenUi: {:?}", resp.payload);
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("Erro IPC em OpenUi: {err}");
            ExitCode::FAILURE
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
