#[cfg(any(windows, test))]
use std::path::Path;

fn library(path: &str) -> Option<(String, Option<String>)> {
    let path = path.replace('\\', "/");
    let parts: Vec<_> = path.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        let next = parts.get(i + 1)?;
        let steam = part.eq_ignore_ascii_case("steamapps") && next.eq_ignore_ascii_case("common");
        let depth = match part.to_ascii_lowercase().as_str() {
            _ if steam => 2,
            "gog galaxy" if next.eq_ignore_ascii_case("games") => 2,
            "ubisoft game launcher" | "battle.net" if next.eq_ignore_ascii_case("games") => 2,
            "epic games"
            | "ea games"
            | "riot games"
            | "xboxgames"
            | "battle.net"
            | "ubisoft game launcher" => 1,
            _ => continue,
        };
        let folder = parts.get(i + depth)?;
        if i + depth + 1 < parts.len()
            && !folder.is_empty()
            && !matches!(
                folder.to_ascii_lowercase().as_str(),
                "launcher"
                    | "riot client"
                    | "directx"
                    | "redistributables"
                    | "engine"
                    | "support"
                    | "bin"
                    | "cache"
                    | "battle.net launcher"
                    | "agent"
            )
        {
            return Some((folder.to_string(), steam.then(|| parts[..=i].join("/"))));
        }
    }
    None
}

pub fn is_game_library(path: &str) -> bool {
    library(path).is_some()
}

pub fn helper(base: &str) -> bool {
    [
        "launcher",
        "webhelper",
        "crashreport",
        "crashservice",
        "crashclient",
        "antitamper",
        "easervice",
        "uninstall",
        "installscript",
        "prereq",
        "crashpad",
        "crashhandler",
        "anticheat",
        "anti-cheat",
        "anti_cheat",
        "battleye",
        "beservice",
        "installer",
        "unins",
        "setup",
        "updater",
        "redist",
        "riotclient",
        "bootstrapper",
        "_eac",
        "_be.exe",
        "overlay",
        "epicwebhelper",
    ]
    .iter()
    .any(|s| base.contains(s))
        || matches!(
            base,
            "steam.exe"
                | "battle.net.exe"
                | "agent.exe"
                | "ubisoftconnect.exe"
                | "eadesktop.exe"
                | "vgc.exe"
                | "vgtray.exe"
                | "gamelaunchhelper.exe"
                | "eabackgroundservice.exe"
                | "galaxyclient.exe"
                | "crashsender.exe"
        )
}

#[cfg(any(windows, test))]
fn acf_name(data: &str, folder: &str) -> Option<String> {
    let field = |key: &str| {
        data.lines().find_map(|line| {
            let mut fields = line.split('"');
            fields.next()?;
            if !fields.next()?.eq_ignore_ascii_case(key) {
                return None;
            }
            fields.next()?;
            Some(fields.next()?.trim().to_owned())
        })
    };
    if !field("installdir")?.eq_ignore_ascii_case(folder) {
        return None;
    }
    field("name").filter(|s| !s.is_empty())
}

#[cfg(any(windows, test))]
fn steam_name(dir: &str, folder: &str) -> Option<String> {
    std::fs::read_dir(Path::new(dir))
        .ok()?
        .flatten()
        .find_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if !name.starts_with("appmanifest_")
                || !name.ends_with(".acf")
                || entry.metadata().ok()?.len() > 1024 * 1024
            {
                return None;
            }
            acf_name(&std::fs::read_to_string(entry.path()).ok()?, folder)
        })
}

#[cfg(any(windows, test))]
fn clean(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let Some(end) = [
            "(64-bit)",
            "(32-bit)",
            "- directx 12",
            "- directx 11",
            "- dx12",
            "- dx11",
            "- vulkan",
            "-win64-shipping",
            "-win32-shipping",
        ]
        .into_iter()
        .find(|x| lower.ends_with(x)) else {
            break;
        };
        s = s[..s.len() - end.len()].trim_end();
    }
    let key: String = s
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if s.is_empty()
        || matches!(
            key.as_str(),
            "unrealgame"
                | "unrealengine"
                | "unrealengine4"
                | "unrealengine5"
                | "unity"
                | "unityplayer"
                | "bootstrappackagedgame"
                | "ue4game"
                | "ue5game"
                | "game"
                | "application"
                | "shipping"
        )
    {
        None
    } else {
        Some(s.to_string())
    }
}

#[cfg(any(windows, test))]
pub fn resolve(path: &str, title: &str, metadata: impl FnOnce() -> Vec<String>) -> String {
    if let Some((folder, dir)) = library(path) {
        return dir.and_then(|d| steam_name(&d, &folder)).unwrap_or(folder);
    }
    let stem = path.rsplit(['\\', '/']).next().unwrap_or(path);
    let stem = stem.rsplit_once('.').map_or(stem, |p| p.0);
    metadata()
        .iter()
        .find_map(|s| clean(s))
        .or_else(|| clean(title))
        .unwrap_or_else(|| {
            clean(stem)
                .unwrap_or_else(|| stem.into())
                .replace(['_', '-'], " ")
                .split_whitespace()
                .map(|word| {
                    let mut chars = word.chars();
                    format!("{}{}", chars.next().unwrap().to_uppercase(), chars.as_str())
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
}

#[cfg(windows)]
pub fn version_names(path: &str) -> Vec<String> {
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{
            GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
        },
    };
    let file: Vec<_> = path.encode_utf16().chain([0]).collect();
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(file.as_ptr()), None);
        if size == 0 || size > 4 * 1024 * 1024 {
            return vec![];
        }
        let mut data = vec![0u32; (size as usize).div_ceil(4)];
        let block = data.as_mut_ptr().cast();
        if GetFileVersionInfoW(PCWSTR(file.as_ptr()), 0, size, block).is_err() {
            return vec![];
        }
        let query = |key: &str| {
            let wide: Vec<_> = key.encode_utf16().chain([0]).collect();
            let mut ptr = std::ptr::null_mut();
            let mut len = 0;
            (VerQueryValueW(block, PCWSTR(wide.as_ptr()), &mut ptr, &mut len).as_bool()
                && !ptr.is_null())
            .then_some((ptr.cast::<u16>(), len as usize))
        };
        let mut translations = vec![];
        if let Some((ptr, n)) = query(r"\VarFileInfo\Translation") {
            for pair in std::slice::from_raw_parts(ptr, n / 2)
                .chunks_exact(2)
                .take(16)
            {
                translations.push(format!("{:04x}{:04x}", pair[0], pair[1]));
            }
        }
        translations.extend(["040904b0".into(), "040904e4".into()]);
        let mut result = vec![];
        for key in ["ProductName", "FileDescription"] {
            for code in &translations {
                if let Some((ptr, n)) = query(&format!(r"\StringFileInfo\{code}\{key}")) {
                    result.push(
                        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, n))
                            .trim_end_matches('\0')
                            .into(),
                    );
                }
            }
        }
        result
    }
}

#[test]
fn offline_sources() {
    let acf = "\"name\" \"Battlefield 6\"\n\"installdir\" \"BF6\"";
    assert_eq!(acf_name(acf, "bf6").unwrap(), "Battlefield 6");
    assert_eq!(acf_name(acf, "other"), None);
    assert_eq!(
        resolve(r"D:\Epic Games\Hades\Bin\game.exe", "title", Vec::new),
        "Hades"
    );
    assert_eq!(
        resolve("a.exe", "Game Name (64-bit) - DirectX 12", || vec![
            "UnrealGame".into()
        ]),
        "Game Name"
    );
    assert_eq!(
        resolve("a.exe", "title", || vec![
            "UnityPlayer".into(),
            "Product".into()
        ]),
        "Product"
    );
    assert_eq!(
        resolve("my_game-Win64-Shipping.exe", "", Vec::new),
        "My Game"
    );
}
