use crate::commands::{begin_voluntary_shutdown, open_or_focus_main, AppState};
use crate::lifecycle::DEFAULT_SAVE_LAST_SECONDS;
use izanagi_core::Command;
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::Manager;

pub const TRAY_ID: &str = "izanagi-tray";
pub const MENU_OPEN_ID: &str = "tray-open";
pub const MENU_TOGGLE_RECORDING_ID: &str = "tray-toggle-recording";
pub const MENU_SAVE_LAST_ID: &str = "tray-save-last";
pub const MENU_QUIT_ID: &str = "tray-quit";

/// Cria o ícone residente na bandeja do Windows via `TrayIconBuilder` (Spec §3.1).
/// - Clique esquerdo simples ou duplo clique chama `open_or_focus_main`.
/// - Menu de contexto: Abrir Izanagi, Pausar/Retomar captura, Salvar últimos 30 s, Sair.
pub fn build_tray(app: &tauri::App) -> Result<TrayIcon, tauri::Error> {
    let open_item = MenuItemBuilder::with_id(MENU_OPEN_ID, "Abrir Izanagi").build(app)?;
    let toggle_item =
        MenuItemBuilder::with_id(MENU_TOGGLE_RECORDING_ID, "Pausar/Retomar captura")
            .build(app)?;
    let save_last_item =
        MenuItemBuilder::with_id(MENU_SAVE_LAST_ID, "Salvar últimos 30 s").build(app)?;
    let quit_item = MenuItemBuilder::with_id(MENU_QUIT_ID, "Sair").build(app)?;

    let menu = MenuBuilder::new(app)
        .item(&open_item)
        .separator()
        .item(&toggle_item)
        .item(&save_last_item)
        .separator()
        .item(&quit_item)
        .build()?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Izanagi")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app_handle, event| {
            let state = app_handle.state::<AppState>();
            match event.id().as_ref() {
                MENU_OPEN_ID => {
                    open_or_focus_main(app_handle, &state);
                }
                MENU_TOGGLE_RECORDING_ID => {
                    let _ = state.handle.submit(Command::ToggleRecording);
                }
                MENU_SAVE_LAST_ID => {
                    let _ = state.handle.submit(Command::SaveLast {
                        seconds: DEFAULT_SAVE_LAST_SECONDS,
                        upload: false,
                    });
                }
                MENU_QUIT_ID => {
                    begin_voluntary_shutdown(app_handle, &state);
                }
                _ => {}
            }
        })
        .on_tray_icon_event(|tray, event| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                let app_handle = tray.app_handle();
                let state = app_handle.state::<AppState>();
                open_or_focus_main(app_handle, &state);
            }
            _ => {}
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    builder.build(app)
}
