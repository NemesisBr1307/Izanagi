use crate::capture::{compute_ultrawide_16_9_crop, CropRect};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// DLLs gráficas usadas como evidência complementar para binários inéditos (seção 5.3).
const GRAPHICS_API_DLLS: &[&str] = &[
    "dxgi.dll",
    "d3d11.dll",
    "d3d12.dll",
    "vulkan-1.dll",
    "opengl32.dll",
];

/// Executáveis excluídos por padrão (seção 5.4: navegadores, editores, players, mensageiros,
/// projetores/gravadores e processos do shell do Windows).
const DEFAULT_BLOCKLIST_BASENAMES: &[&str] = &[
    // Navegadores
    "electron.exe",
    "msedgewebview2.exe",
    "resolve.exe",
    "adobe premiere pro.exe",
    "afterfx.exe",
    "capcut.exe",
    "obsidian.exe",
    "figma.exe",
    "opera_gx.exe",
    "mediaplayer.exe",
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "waterfox.exe",
    "arc.exe",
    // Editores e IDEs
    "code.exe",
    "devenv.exe",
    "idea64.exe",
    "clion64.exe",
    "rustrover64.exe",
    "sublime_text.exe",
    "notepad++.exe",
    "notepad.exe",
    "cursor.exe",
    "windsurf.exe",
    // Players de mídia
    "vlc.exe",
    "mpv.exe",
    "wmplayer.exe",
    "mpc-hc64.exe",
    "mpc-be64.exe",
    "potplayermini64.exe",
    "spotify.exe",
    "music.ui.exe",
    // Mensageiros
    "discord.exe",
    "discordptb.exe",
    "discordcanary.exe",
    "slack.exe",
    "teams.exe",
    "ms-teams.exe",
    "telegram.exe",
    "whatsapp.exe",
    "zoom.exe",
    "skype.exe",
    // Projetores/gravadores de captura e o próprio Izanagi
    "obs64.exe",
    "obs32.exe",
    "streamlabs obs.exe",
    "xsplit.broadcaster.exe",
    "sharex.exe",
    "nvidia share.exe",
    "izanagi.exe",
];

fn system_or_widget(key: &str) -> bool {
    key.contains(r"\windows\system32\")
        || key.contains(r"\windows\syswow64\")
        || key.contains("microsoft.screensketch")
        || key.contains("microsoft.windows.shellexperiencehost")
        || key.contains("microsoft.windows.startmenuexperiencehost")
        || matches!(exe_basename(key),
            "snippingtool.exe" | "screenclippinghost.exe" | "screensketch.exe"
            | "searchhost.exe" | "shellexperiencehost.exe" | "textinputhost.exe"
            | "startmenuexperiencehost.exe" | "lockapp.exe" | "explorer.exe"
            | "logonui.exe" | "taskmgr.exe" | "dwm.exe" | "desktopduck.exe"
            | "desktop duck.exe" | "goosedesktop.exe")
}

/// Classes Win32 de shell/sistema ignoradas na detecção (seção 3 e 5.1).
pub fn is_ignored_shell_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "MultitaskingViewFrame"
            | "ForegroundStaging"
            | "XamlExplorerHostIslandWindow"
            | "TaskListThumbnailWnd"
            | "LockScreenBackstopFrame"
            | "Windows.UI.Core.CoreWindow"
            | "DV2ControlHost"
    )
}

/// Normaliza uma chave persistente de executável ou pacote UWP (sem distinção de caixa,
/// separadores padronizados e sem prefixo `\\?\`).
pub fn normalize_exe_key(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(pkg) = trimmed
        .strip_prefix("uwp:")
        .or_else(|| trimmed.strip_prefix("UWP:"))
    {
        return format!("uwp:{}", pkg.trim().to_ascii_lowercase());
    }
    let mut normalized = trimmed.replace('/', "\\").to_ascii_lowercase();
    if let Some(stripped) = normalized.strip_prefix("\\\\?\\") {
        normalized = stripped.to_string();
    }
    normalized
}

/// Extrai o nome do executável (basename) em minúsculas a partir de uma chave normalizada.
pub fn exe_basename(normalized_key: &str) -> &str {
    if normalized_key.starts_with("uwp:") {
        return normalized_key;
    }
    normalized_key
        .rsplit('\\')
        .next()
        .unwrap_or(normalized_key)
}

/// Identidade de execução: `HWND + PID + tempo de criação do processo` (seção 5).
/// Um PID reciclado possui `process_creation_time_100ns` distinto e nunca herda sessão.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcessRuntimeIdentity {
    pub hwnd: u64,
    pub pid: u32,
    pub process_creation_time_100ns: u64,
}

impl ProcessRuntimeIdentity {
    pub fn same_process(&self, other: &Self) -> bool {
        self.pid == other.pid
            && self.process_creation_time_100ns == other.process_creation_time_100ns
    }

    pub fn same_window(&self, other: &Self) -> bool {
        self.same_process(other) && self.hwnd == other.hwnd
    }

    pub fn is_recycled_pid_of(&self, previous: &Self) -> bool {
        self.pid == previous.pid
            && self.process_creation_time_100ns != previous.process_creation_time_100ns
    }
}

/// Identidade persistente do executável canônico ou pacote UWP resolvido (seção 5).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GameIdentity {
    pub exe_key: String,
    pub display_name: String,
    pub is_uwp: bool,
}

impl GameIdentity {
    pub fn from_exe_path(path: impl AsRef<str>, display_name: impl Into<String>) -> Self {
        Self {
            exe_key: normalize_exe_key(path.as_ref()),
            display_name: display_name.into(),
            is_uwp: false,
        }
    }

    pub fn from_uwp_package(package_id: impl AsRef<str>, display_name: impl Into<String>) -> Self {
        let raw = package_id.as_ref().trim();
        let key = if raw.to_ascii_lowercase().starts_with("uwp:") {
            normalize_exe_key(raw)
        } else {
            normalize_exe_key(&format!("uwp:{raw}"))
        };
        Self {
            exe_key: key,
            display_name: display_name.into(),
            is_uwp: true,
        }
    }
}

/// Entrada no catálogo local de jogos reconhecidos ou previamente confirmados pelo usuário.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogGameRule {
    pub exe_key: String,
    pub display_name: String,
}

impl CatalogGameRule {
    pub fn new(exe_key: impl AsRef<str>, display_name: impl Into<String>) -> Self {
        Self {
            exe_key: normalize_exe_key(exe_key.as_ref()),
            display_name: display_name.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectPx {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn from_size(width: i32, height: i32) -> Self {
        Self {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        }
    }

    pub fn width(self) -> u32 {
        self.right.saturating_sub(self.left).max(0) as u32
    }

    pub fn height(self) -> u32 {
        self.bottom.saturating_sub(self.top).max(0) as u32
    }

    pub fn has_area(self) -> bool {
        self.width() > 0 && self.height() > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorGeometry {
    pub bounds: RectPx,
    pub dpi_scale_percent: u32,
}

impl MonitorGeometry {
    pub const fn new(width: i32, height: i32, dpi_scale_percent: u32) -> Self {
        Self {
            bounds: RectPx::from_size(width, height),
            dpi_scale_percent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowStyleFlags {
    #[serde(default)]
    pub extended_style: u32,
    pub is_visible: bool,
    pub is_minimized: bool,
    pub is_cloaked: bool,
    pub is_borderless: bool,
    pub is_own_process: bool,
    pub is_desktop_or_shell: bool,
    pub window_class: String,
}

impl Default for WindowStyleFlags {
    fn default() -> Self {
        Self {
            extended_style: 0,
            is_visible: true,
            is_minimized: false,
            is_cloaked: false,
            is_borderless: true,
            is_own_process: false,
            is_desktop_or_shell: false,
            window_class: "GameWindowClass".to_string(),
        }
    }
}

/// Resultado da sondagem facultativa via ToolHelp (seção 5.3).
/// `AccessDenied` e `PartialSnapshot` são neutros ("sem evidência"), nunca erro fatal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModuleProbeStatus {
    Loaded(Vec<String>),
    AccessDenied,
    PartialSnapshot,
    Unavailable,
}

impl ModuleProbeStatus {
    pub fn has_graphics_dll(&self) -> bool {
        match self {
            Self::Loaded(modules) => modules.iter().any(|m| {
                let lower = m.trim().to_ascii_lowercase();
                let base = lower.rsplit('\\').next().unwrap_or(&lower);
                GRAPHICS_API_DLLS.contains(&base)
            }),
            Self::AccessDenied | Self::PartialSnapshot | Self::Unavailable => false,
        }
    }

    pub fn is_neutral(&self) -> bool {
        matches!(
            self,
            Self::AccessDenied | Self::PartialSnapshot | Self::Unavailable
        )
    }
}

/// Fotografia da janela em foco fornecida pelo detector Win32 (B5) ou por testes (B1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundWindowSnapshot {
    pub runtime: ProcessRuntimeIdentity,
    /// `None` indica identidade ilegível (`QueryFullProcessImageNameW` falhou ou vazio) — nunca autoriza.
    pub persistent_identity: Option<GameIdentity>,
    pub window_rect: RectPx,
    pub client_rect: RectPx,
    pub monitor: MonitorGeometry,
    pub style: WindowStyleFlags,
    pub wgc_available: bool,
    pub has_audio_activity: bool,
    pub module_probe: ModuleProbeStatus,
    pub is_screen_locked: bool,
    pub is_system_suspended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GeometryKind {
    FullscreenOrBorderless,
    UltrawideFullscreen,
    CenteredPillarboxed {
        left_margin_px: i32,
        right_margin_px: i32,
    },
    Windowed,
}

impl GeometryKind {
    pub fn qualifies_for_unknown_heuristic(self) -> bool {
        matches!(
            self,
            Self::FullscreenOrBorderless
                | Self::UltrawideFullscreen
                | Self::CenteredPillarboxed { .. }
        )
    }
}

/// Classifica a geometria física DWM da janela em relação ao monitor (seção 5.3).
pub fn classify_geometry(window_rect: RectPx, monitor: MonitorGeometry) -> GeometryKind {
    const EDGE_TOLERANCE_PX: i32 = 4;
    const SYMMETRY_TOLERANCE_PX: i32 = 8;

    let mon = monitor.bounds;
    if !window_rect.has_area() || !mon.has_area() {
        return GeometryKind::Windowed;
    }

    let left_margin = window_rect.left - mon.left;
    let right_margin = mon.right - window_rect.right;
    let top_margin = window_rect.top - mon.top;
    let bottom_margin = mon.bottom - window_rect.bottom;

    let covers_height =
        top_margin.abs() <= EDGE_TOLERANCE_PX && bottom_margin.abs() <= EDGE_TOLERANCE_PX;
    let covers_width =
        left_margin.abs() <= EDGE_TOLERANCE_PX && right_margin.abs() <= EDGE_TOLERANCE_PX;

    if covers_height && covers_width {
        let w = window_rect.width();
        let h = window_rect.height();
        // Ultrawide: razão > 2.0 (ex.: 21:9 3440x1440, 32:9 5120x1440 ou 3840x1080).
        if u64::from(w) * 10 > u64::from(h) * 20 {
            return GeometryKind::UltrawideFullscreen;
        }
        return GeometryKind::FullscreenOrBorderless;
    }

    // Imagem centralizada com margens laterais simétricas (ex.: 16:9 centralizado em 32:9).
    if covers_height
        && left_margin > EDGE_TOLERANCE_PX
        && right_margin > EDGE_TOLERANCE_PX
        && (left_margin - right_margin).abs() <= SYMMETRY_TOLERANCE_PX
    {
        return GeometryKind::CenteredPillarboxed {
            left_margin_px: left_margin,
            right_margin_px: right_margin,
        };
    }

    GeometryKind::Windowed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuthorizationSource {
    Allowlist,
    Catalog,
    Automatic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VetoReason {
    ScreenLocked,
    SystemSuspended,
    OwnWindow,
    DesktopOrShell,
    Invisible,
    Minimized,
    Cloaked,
    NoClientArea,
    UnreadableIdentity,
    Blocklisted,
    WgcUnavailable,
    StrictModeOnlyAllowlist,
    InsufficientEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DetectionDecision {
    Authorized {
        identity: GameIdentity,
        source: AuthorizationSource,
        geometry: GeometryKind,
        ultrawide_crop: Option<CropRect>,
    },
    /// Binário inédito com evidência forte: sugerir confirmação única na bandeja,
    /// sem gravar antes da autorização (seção 5.4).
    SuggestConfirmation {
        identity: GameIdentity,
        geometry: GeometryKind,
        has_graphics_dll: bool,
        has_audio_activity: bool,
        module_probe_neutral: bool,
    },
    Rejected(VetoReason),
}

/// Conjunto compilado de regras de detecção (allowlist, blocklist, catálogo e opções).
#[derive(Debug, Clone, Default)]
pub struct DetectionRules {
    pub strict_mode: bool,
    pub ultrawide_16_9_crop: bool,
    allowlist: HashSet<String>,
    blocklist: HashSet<String>,
    catalog: std::collections::HashMap<String, String>,
}

impl DetectionRules {
    pub fn new(
        strict_mode: bool,
        ultrawide_16_9_crop: bool,
        allowlist: &[String],
        user_blocklist: &[String],
        known_catalog: &[CatalogGameRule],
    ) -> Self {
        let mut blocklist: HashSet<String> = DEFAULT_BLOCKLIST_BASENAMES
            .iter()
            .map(|s| s.to_string())
            .collect();
        for entry in user_blocklist {
            let norm = normalize_exe_key(entry);
            if !norm.is_empty() {
                blocklist.insert(norm);
            }
        }

        let allowlist = allowlist
            .iter()
            .map(|s| normalize_exe_key(s))
            .filter(|s| !s.is_empty())
            .collect();

        let catalog = known_catalog
            .iter()
            .map(|r| {
                (
                    normalize_exe_key(&r.exe_key),
                    r.display_name.trim().to_owned(),
                )
            })
            .filter(|(s, _)| !s.is_empty())
            .collect();

        Self {
            strict_mode,
            ultrawide_16_9_crop,
            allowlist,
            blocklist,
            catalog,
        }
    }

    pub fn is_blocklisted(&self, normalized_key: &str) -> bool {
        let base = exe_basename(normalized_key);
        self.blocklist.contains(normalized_key) || self.blocklist.contains(base)
    }

    pub fn is_allowlisted(&self, normalized_key: &str) -> bool {
        let base = exe_basename(normalized_key);
        self.allowlist.contains(normalized_key) || self.allowlist.contains(base)
    }

    pub fn is_in_catalog(&self, normalized_key: &str) -> bool {
        let base = exe_basename(normalized_key);
        self.catalog.contains_key(normalized_key) || self.catalog.contains_key(base)
    }

    pub fn add_confirmed_game(&mut self, exe_key: &str) {
        let norm = normalize_exe_key(exe_key);
        if !norm.is_empty() {
            self.catalog.entry(norm).or_default();
        }
    }

    /// Avalia uma fotografia de janela segundo as 4 etapas da seção 5.
    pub fn evaluate(&self, snapshot: &ForegroundWindowSnapshot) -> DetectionDecision {
        // Etapa 1 — Vetos absolutos (prevalecem sobre allowlist e catálogo).
        if snapshot.is_screen_locked {
            return DetectionDecision::Rejected(VetoReason::ScreenLocked);
        }
        if snapshot.is_system_suspended {
            return DetectionDecision::Rejected(VetoReason::SystemSuspended);
        }
        if snapshot.style.is_own_process {
            return DetectionDecision::Rejected(VetoReason::OwnWindow);
        }
        if snapshot.style.is_desktop_or_shell
            || is_ignored_shell_class(&snapshot.style.window_class)
        {
            return DetectionDecision::Rejected(VetoReason::DesktopOrShell);
        }
        if !snapshot.style.is_visible {
            return DetectionDecision::Rejected(VetoReason::Invisible);
        }
        if snapshot.style.is_minimized {
            return DetectionDecision::Rejected(VetoReason::Minimized);
        }
        if snapshot.style.is_cloaked {
            return DetectionDecision::Rejected(VetoReason::Cloaked);
        }
        if !snapshot.client_rect.has_area() || !snapshot.window_rect.has_area() {
            return DetectionDecision::Rejected(VetoReason::NoClientArea);
        }

        // Identidade ilegível nunca autoriza captura.
        let Some(raw_identity) = snapshot.persistent_identity.as_ref() else {
            return DetectionDecision::Rejected(VetoReason::UnreadableIdentity);
        };
        let normalized_key = normalize_exe_key(&raw_identity.exe_key);
        if normalized_key.is_empty() {
            return DetectionDecision::Rejected(VetoReason::UnreadableIdentity);
        }

        // Bloqueio prevalece sobre allowlist e catálogo (seção 5.1).
        if self.is_blocklisted(&normalized_key) {
            return DetectionDecision::Rejected(VetoReason::Blocklisted);
        }

        if !snapshot.wgc_available {
            return DetectionDecision::Rejected(VetoReason::WgcUnavailable);
        }

        let identity = GameIdentity {
            exe_key: normalized_key.clone(),
            display_name: self
                .catalog
                .get(&normalized_key)
                .or_else(|| self.catalog.get(exe_basename(&normalized_key)))
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or_else(|| raw_identity.display_name.clone()),
            is_uwp: raw_identity.is_uwp,
        };

        let geometry = classify_geometry(snapshot.window_rect, snapshot.monitor);
        let ultrawide_crop = if self.ultrawide_16_9_crop {
            let w = snapshot.client_rect.width();
            let h = snapshot.client_rect.height();
            let crop = compute_ultrawide_16_9_crop(w, h);
            if crop.width > 0 && crop.width < (w & !1) {
                Some(crop)
            } else {
                None
            }
        } else {
            None
        };

        // Etapa 2 — Allowlist explícita e catálogo local (aceitam janela ou fullscreen,
        // inclusive quando ToolHelp retorna ERROR_ACCESS_DENIED por anti-cheat).
        if self.is_allowlisted(&normalized_key) {
            return DetectionDecision::Authorized {
                identity,
                source: AuthorizationSource::Allowlist,
                geometry,
                ultrawide_crop,
            };
        }

        // Antes do catálogo: versões antigas podiam memorizar overlays como jogos.
        if system_or_widget(&normalized_key) {
            return DetectionDecision::Rejected(VetoReason::Blocklisted);
        }
        // WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED
        const AUXILIARY: u32 = 0x80 | 0x0800_0000 | 0x20 | 0x0008_0000;
        let w = snapshot.client_rect.width();
        let h = snapshot.client_rect.height();
        let screen = snapshot.monitor.bounds;
        if snapshot.style.extended_style & AUXILIARY != 0
            || w < 640 || h < 360
            || u64::from(w) * u64::from(h) < u64::from(screen.width()) * u64::from(screen.height()) / 12
        {
            return DetectionDecision::Rejected(VetoReason::InsufficientEvidence);
        }

        if self.strict_mode {
            return DetectionDecision::Rejected(VetoReason::StrictModeOnlyAllowlist);
        }

        if self.is_in_catalog(&normalized_key) {
            return DetectionDecision::Authorized {
                identity,
                source: AuthorizationSource::Catalog,
                geometry,
                ultrawide_crop,
            };
        }

        if super::names::helper(exe_basename(&normalized_key))
            || snapshot.style.window_class.starts_with("Chrome_WidgetWin")
        {
            return DetectionDecision::Rejected(VetoReason::Blocklisted);
        }
        if super::names::is_game_library(&normalized_key)
            || (matches!(
                geometry,
                GeometryKind::FullscreenOrBorderless | GeometryKind::UltrawideFullscreen
            ) && snapshot.module_probe.has_graphics_dll())
        {
            return DetectionDecision::Authorized {
                identity,
                source: AuthorizationSource::Automatic,
                geometry,
                ultrawide_crop,
            };
        }
        if !geometry.qualifies_for_unknown_heuristic() {
            return DetectionDecision::Rejected(VetoReason::InsufficientEvidence);
        }

        let has_graphics_dll = snapshot.module_probe.has_graphics_dll();
        let module_probe_neutral = snapshot.module_probe.is_neutral();

        // Exige geometria compatível + evidência gráfica ou (quando ToolHelp é neutro) áudio ativo.
        let strong_signal =
            has_graphics_dll || (module_probe_neutral && snapshot.has_audio_activity);
        if strong_signal {
            DetectionDecision::SuggestConfirmation {
                identity,
                geometry,
                has_graphics_dll,
                has_audio_activity: snapshot.has_audio_activity,
                module_probe_neutral,
            }
        } else {
            DetectionDecision::Rejected(VetoReason::InsufficientEvidence)
        }
    }
}
