use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Subchave do registro por usuário (`HKCU`) para autostart opt-in no Windows.
pub const AUTOSTART_REGISTRY_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// Nome exclusivo do valor gravado pelo Izanagi sob `HKCU\...\Run`.
pub const AUTOSTART_VALUE_NAME: &str = "Izanagi";
/// Flag fixa passada ao iniciar minimizado na bandeja pelo Windows.
pub const AUTOSTART_TRAY_ARG: &str = "--tray";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub registered_command: Option<String>,
    pub current_exe_command: Option<String>,
    pub path_matches_current_exe: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostartError {
    UnsupportedPlatform,
    InvalidExecutablePath(String),
    Registry(String),
}

impl std::fmt::Display for AutostartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                write!(f, "autostart no registro HKCU requer plataforma Windows")
            }
            Self::InvalidExecutablePath(m) => {
                write!(f, "caminho de executável inválido para autostart: {m}")
            }
            Self::Registry(m) => write!(f, "erro no registro do Windows (HKCU\\...\\Run): {m}"),
        }
    }
}

impl std::error::Error for AutostartError {}

/// Formata o comando seguro `"<caminho_absoluto>" --tray` gravado em `HKCU\...\Run\Izanagi`.
pub fn format_autostart_command(exe_path: &Path) -> Result<String, AutostartError> {
    let raw = strip_win32_verbatim_prefix(&exe_path.to_string_lossy());
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AutostartError::InvalidExecutablePath(
            "caminho vazio".to_string(),
        ));
    }
    if trimmed.contains('"') || trimmed.contains('\0') || trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(AutostartError::InvalidExecutablePath(
            "caminho contém caracteres de controle ou aspas proibidos".to_string(),
        ));
    }
    if (trimmed.starts_with("\\\\") && !trimmed.starts_with("\\\\?\\")) || trimmed.starts_with("//") {
        return Err(AutostartError::InvalidExecutablePath(
            "caminho remoto UNC não é permitido no autostart".to_string(),
        ));
    }
    let has_windows_drive = trimmed.len() >= 3
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
        && (trimmed.as_bytes()[2] == b'\\' || trimmed.as_bytes()[2] == b'/');
    if !exe_path.is_absolute() && !has_windows_drive {
        return Err(AutostartError::InvalidExecutablePath(
            "caminho do executável deve ser absoluto".to_string(),
        ));
    }
    Ok(format!("\"{trimmed}\" {AUTOSTART_TRAY_ARG}"))
}

/// Faz o parsing de um valor `"<exe>" <args...>` (ou sem aspas) lido de `HKCU\...\Run`.
pub fn parse_autostart_command(raw: &str) -> Option<(PathBuf, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end_quote = rest.find('"')?;
        let exe = &rest[..end_quote];
        if exe.trim().is_empty() {
            return None;
        }
        let args = rest[end_quote + 1..]
            .split_whitespace()
            .map(|s| s.to_string())
            .collect();
        Some((PathBuf::from(exe), args))
    } else {
        let mut parts = trimmed.split_whitespace();
        let exe = parts.next()?;
        let args = parts.map(|s| s.to_string()).collect();
        Some((PathBuf::from(exe), args))
    }
}

/// Verifica se o valor registrado em `HKCU\...\Run` aponta para `current_exe` com a flag `--tray`.
/// Útil para detectar quando o executável portátil foi movido para outra pasta.
pub fn autostart_matches_executable(raw_value: &str, current_exe: &Path) -> bool {
    let Some((reg_exe, args)) = parse_autostart_command(raw_value) else {
        return false;
    };
    let has_tray_arg = args.iter().any(|a| a == AUTOSTART_TRAY_ARG);
    if !has_tray_arg {
        return false;
    }
    normalize_exe_compare(&reg_exe) == normalize_exe_compare(current_exe)
}

fn strip_win32_verbatim_prefix(raw: &str) -> String {
    if let Some(stripped) = raw.strip_prefix("\\\\?\\") {
        stripped.to_string()
    } else {
        raw.to_string()
    }
}

fn normalize_exe_compare(path: &Path) -> String {
    strip_win32_verbatim_prefix(&path.to_string_lossy())
        .replace('/', "\\")
        .trim()
        .to_ascii_lowercase()
}

/// Consulta o estado real do valor `"Izanagi"` em `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn query_autostart_status(current_exe: Option<&Path>) -> Result<AutostartStatus, AutostartError> {
    #[cfg(windows)]
    {
        win_reg::query_status_windows(current_exe)
    }

    #[cfg(not(windows))]
    {
        let _ = current_exe;
        Err(AutostartError::UnsupportedPlatform)
    }
}

/// Ativa ou desativa o autostart opt-in gravando/removendo exclusivamente o valor `"Izanagi"`
/// sob `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_autostart_enabled(
    enabled: bool,
    current_exe: Option<&Path>,
) -> Result<AutostartStatus, AutostartError> {
    #[cfg(windows)]
    {
        win_reg::set_enabled_windows(enabled, current_exe)
    }

    #[cfg(not(windows))]
    {
        let _ = (enabled, current_exe);
        Err(AutostartError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
mod win_reg {
    use super::{
        autostart_matches_executable, format_autostart_command, AutostartError, AutostartStatus,
        AUTOSTART_REGISTRY_SUBKEY, AUTOSTART_VALUE_NAME,
    };
    use std::path::{Path, PathBuf};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, REG_VALUE_TYPE,
    };

    struct RegKeyGuard(HKEY);
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn resolve_exe_path(explicit: Option<&Path>) -> Result<PathBuf, AutostartError> {
        let path = match explicit {
            Some(p) => p.to_path_buf(),
            None => std::env::current_exe().map_err(|e| {
                AutostartError::InvalidExecutablePath(format!(
                    "falha ao resolver current_exe: {e}"
                ))
            })?,
        };
        Ok(std::fs::canonicalize(&path).unwrap_or(path))
    }

    fn read_run_value() -> Result<Option<String>, AutostartError> {
        let subkey = to_wide_nul(AUTOSTART_REGISTRY_SUBKEY);
        let value_name = to_wide_nul(AUTOSTART_VALUE_NAME);
        let mut hkey = HKEY::default();
        let open_err = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                0,
                KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if open_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if open_err != ERROR_SUCCESS {
            return Err(AutostartError::Registry(format!(
                "RegOpenKeyExW falhou com código {}",
                open_err.0
            )));
        }
        let _guard = RegKeyGuard(hkey);

        let mut value_type = REG_VALUE_TYPE::default();
        let mut byte_len: u32 = 0;
        let probe_err = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(value_name.as_ptr()),
                None,
                Some(&mut value_type),
                None,
                Some(&mut byte_len),
            )
        };
        if probe_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if probe_err != ERROR_SUCCESS {
            return Err(AutostartError::Registry(format!(
                "RegQueryValueExW(size) falhou com código {}",
                probe_err.0
            )));
        }
        if byte_len == 0 {
            return Ok(Some(String::new()));
        }

        let mut buf = vec![0u8; byte_len as usize];
        let read_err = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(value_name.as_ptr()),
                None,
                Some(&mut value_type),
                Some(buf.as_mut_ptr()),
                Some(&mut byte_len),
            )
        };
        if read_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if read_err != ERROR_SUCCESS {
            return Err(AutostartError::Registry(format!(
                "RegQueryValueExW(read) falhou com código {}",
                read_err.0
            )));
        }

        let u16_units: Vec<u16> = buf[..(byte_len as usize)]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let end = u16_units
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(u16_units.len());
        Ok(Some(String::from_utf16_lossy(&u16_units[..end])))
    }

    pub(super) fn query_status_windows(
        current_exe: Option<&Path>,
    ) -> Result<AutostartStatus, AutostartError> {
        let exe = resolve_exe_path(current_exe)?;
        let expected_cmd = format_autostart_command(&exe)?;
        let registered = read_run_value()?;
        let path_matches = registered
            .as_deref()
            .is_some_and(|raw| autostart_matches_executable(raw, &exe));
        Ok(AutostartStatus {
            enabled: registered.is_some(),
            registered_command: registered,
            current_exe_command: Some(expected_cmd),
            path_matches_current_exe: path_matches,
        })
    }

    pub(super) fn set_enabled_windows(
        enabled: bool,
        current_exe: Option<&Path>,
    ) -> Result<AutostartStatus, AutostartError> {
        let exe = resolve_exe_path(current_exe)?;
        let subkey = to_wide_nul(AUTOSTART_REGISTRY_SUBKEY);
        let value_name = to_wide_nul(AUTOSTART_VALUE_NAME);

        let mut hkey = HKEY::default();
        let open_err = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey.as_ptr()),
                0,
                KEY_SET_VALUE | KEY_QUERY_VALUE,
                &mut hkey,
            )
        };
        if open_err != ERROR_SUCCESS {
            return Err(AutostartError::Registry(format!(
                "RegOpenKeyExW(write) falhou com código {}",
                open_err.0
            )));
        }
        let _guard = RegKeyGuard(hkey);

        if enabled {
            let cmd = format_autostart_command(&exe)?;
            let wide = to_wide_nul(&cmd);
            let bytes =
                unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
            let write_err = unsafe {
                RegSetValueExW(hkey, PCWSTR(value_name.as_ptr()), 0, REG_SZ, Some(bytes))
            };
            if write_err != ERROR_SUCCESS {
                return Err(AutostartError::Registry(format!(
                    "RegSetValueExW falhou com código {}",
                    write_err.0
                )));
            }
        } else {
            let del_err = unsafe { RegDeleteValueW(hkey, PCWSTR(value_name.as_ptr())) };
            if del_err != ERROR_SUCCESS && del_err != ERROR_FILE_NOT_FOUND {
                return Err(AutostartError::Registry(format!(
                    "RegDeleteValueW falhou com código {}",
                    del_err.0
                )));
            }
        }
        drop(_guard);

        query_status_windows(Some(&exe))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_parses_quoted_autostart_command_with_tray_flag() {
        let exe = PathBuf::from("C:\\Program Files\\Izanagi Portable\\izanagi.exe");
        let formatted = format_autostart_command(&exe).expect("deve formatar comando");
        assert_eq!(
            formatted,
            "\"C:\\Program Files\\Izanagi Portable\\izanagi.exe\" --tray"
        );

        let (parsed_exe, args) =
            parse_autostart_command(&formatted).expect("deve fazer parse do comando");
        assert_eq!(parsed_exe, exe);
        assert_eq!(args, vec!["--tray"]);
        assert!(autostart_matches_executable(&formatted, &exe));
    }

    #[test]
    fn detects_moved_portable_executable_and_rejects_unsafe_paths() {
        let old_exe = PathBuf::from("D:\\Games\\Izanagi\\izanagi.exe");
        let moved_exe = PathBuf::from("E:\\Tools\\Izanagi\\izanagi.exe");
        let cmd = format_autostart_command(&old_exe).unwrap();

        assert!(autostart_matches_executable(
            &cmd,
            Path::new("d:/games/izanagi/izanagi.exe")
        ));
        assert!(!autostart_matches_executable(&cmd, &moved_exe));
        assert!(!autostart_matches_executable(
            "\"D:\\Games\\Izanagi\\izanagi.exe\"",
            &old_exe
        ));

        assert!(format_autostart_command(Path::new("\\\\server\\share\\izanagi.exe")).is_err());
        assert!(format_autostart_command(Path::new("relative\\izanagi.exe")).is_err());
        assert!(format_autostart_command(Path::new("C:\\Bad\"Quote\\izanagi.exe")).is_err());
    }
}
