pub mod autostart;
pub mod shortcuts;

pub use autostart::{
    autostart_matches_executable, format_autostart_command, parse_autostart_command,
    query_autostart_status, set_autostart_enabled, AutostartError, AutostartStatus,
    AUTOSTART_REGISTRY_SUBKEY, AUTOSTART_TRAY_ARG, AUTOSTART_VALUE_NAME,
};
pub use shortcuts::{
    validate_shortcut_bindings, GlobalShortcutManager, ShortcutAction, ShortcutBinding,
    ShortcutConflictDetail, ShortcutError, ShortcutEvent, ShortcutModifiers,
    ShortcutRegistrationOutcome,
};
