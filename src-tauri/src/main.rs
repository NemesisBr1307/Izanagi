#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use izanagi_tauri_lib::lifecycle::{parse_pre_tauri_args, PreTauriCliAction};
use izanagi_tauri_lib::win32::attach_parent_console_if_needed;
use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Tratamento CLI pré-Tauri: nunca inicializa Tauri, single-instance, bandeja, daemon.lock ou index.sqlite.
    match parse_pre_tauri_args(&args) {
        PreTauriCliAction::Probe | PreTauriCliAction::Capabilities => {
            attach_parent_console_if_needed();
            let caps = izanagi_core::probe_capabilities();
            match serde_json::to_string_pretty(&caps) {
                Ok(json) => {
                    let mut out = std::io::stdout().lock();
                    let _ = writeln!(out, "{json}");
                    let _ = out.flush();
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    let mut err_out = std::io::stderr().lock();
                    let _ = writeln!(err_out, "Falha ao serializar capacidades: {err}");
                    let _ = err_out.flush();
                    ExitCode::FAILURE
                }
            }
        }
        PreTauriCliAction::Version => {
            attach_parent_console_if_needed();
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{} {}", izanagi_core::APP_NAME, env!("CARGO_PKG_VERSION"));
            let _ = out.flush();
            ExitCode::SUCCESS
        }
        PreTauriCliAction::Help => {
            attach_parent_console_if_needed();
            let mut out = std::io::stdout().lock();
            let _ = writeln!(
                out,
                "{} v{} (protocolo v{})\nUso:\n  izanagi [--tray]\n  izanagi --probe | --capabilities | --version | --help",
                izanagi_core::APP_NAME,
                env!("CARGO_PKG_VERSION"),
                izanagi_core::PROTOCOL_VERSION
            );
            let _ = out.flush();
            ExitCode::SUCCESS
        }
        PreTauriCliAction::RunApp { start_in_tray } => {
            match izanagi_tauri_lib::run_app(start_in_tray) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    izanagi_core::logging::log(format!("Encerramento com erro: {err}"));
                    ExitCode::FAILURE
                }
            }
        }
    }
}
