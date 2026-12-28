#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use std::process::ExitCode;

fn print_usage() {
    eprintln!(
        "{} v{} (protocolo v{})\nUso:\n  izanagi [--probe]\n  izanagi --daemon   (esqueleto B0; ciclo residente no B4)\n  izanagi --ui       (esqueleto B0; interface wgpu DX12 no B4)\n  izanagi --version\n  izanagi --help",
        izanagi::APP_NAME,
        env!("CARGO_PKG_VERSION"),
        izanagi::PROTOCOL_VERSION
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.as_slice() {
        [] => run_probe(),
        [flag] if flag == "--probe" || flag == "--capabilities" => run_probe(),
        [flag] if flag == "--version" || flag == "-V" => {
            println!("{} {}", izanagi::APP_NAME, env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        [flag] if flag == "--help" || flag == "-h" => {
            print_usage();
            ExitCode::SUCCESS
        }
        [flag] if flag == "--daemon" || flag == "--ui" => {
            eprintln!(
                "Modo {flag} reservado no esqueleto B0; execução completa entra no lote B4."
            );
            ExitCode::SUCCESS
        }
        _ => {
            print_usage();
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
