use crate::detect::rules::{normalize_exe_key, CatalogGameRule};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

pub const GB_DECIMAL: u64 = 1_000_000_000;
pub const DEFAULT_MAX_WIDTH: u32 = 1920;
pub const DEFAULT_MAX_HEIGHT: u32 = 1080;
pub const DEFAULT_FPS: u32 = 60;
pub const DEFAULT_VIDEO_BITRATE_BPS: u64 = 12_000_000;
pub const DEFAULT_AAC_BITRATE_BPS: u64 = 128_000;
pub const DEFAULT_AAC_STREAM_COUNT: u64 = 4;
pub const DEFAULT_RETENTION_SECS: u64 = 7_200; // 2 horas
pub const DEFAULT_MAX_BUFFER_BYTES: u64 = 15 * GB_DECIMAL; // 15 GB decimais
pub const DEFAULT_MIN_FREE_RESERVE_BYTES: u64 = 2 * GB_DECIMAL; // 2 GB decimais
pub const DEFAULT_PAUSE_RESOURCE_RELEASE_MS: u64 = 10_000; // 10 s (seção 5)
pub const DEFAULT_STABILITY_MS: u64 = 750; // 750 ms (seção 5.4)
pub const DEFAULT_RECONCILE_INTERVAL_MS: u64 = 1_000; // 1 s (seção 5)
pub const DEFAULT_THUMBNAIL_INTERVAL_SECS: u64 = 2;
pub const DEFAULT_ESTIMATED_JPEG_BYTES: u64 = 8_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioMixConfig {
    pub game_gain: f32,
    pub discord_gain: f32,
    pub mic_gain: f32,
    pub game_muted: bool,
    pub discord_muted: bool,
    pub mic_muted: bool,
    pub microphone_enabled: bool,
    /// Campos JSON desconhecidos preservados em builds offline (Spec §6.5).
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for AudioMixConfig {
    fn default() -> Self {
        Self {
            game_gain: 1.0,
            discord_gain: 1.0,
            mic_gain: 1.0,
            game_muted: false,
            discord_muted: false,
            mic_muted: false,
            // Microfone exige escolha explícita (seção 1).
            microphone_enabled: false,
            extra: serde_json::Map::new(),
        }
    }
}

fn default_pause_when_minimized() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    pub revision: u64,
    pub buffer_root: PathBuf,
    pub export_root: PathBuf,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub video_bitrate_bps: u64,
    pub aac_bitrate_bps: u64,
    pub retention_secs: u64,
    pub max_buffer_bytes: u64,
    pub min_free_reserve_bytes: u64,
    pub pause_resource_release_ms: u64,
    pub stability_ms: u64,
    pub reconcile_interval_ms: u64,
    pub strict_mode: bool,
    pub auto_record_on_start: bool,
    /// Pausar automaticamente quando a janela do jogo for minimizada (`IsIconic`).
    #[serde(default = "default_pause_when_minimized")]
    pub pause_when_minimized: bool,
    /// Pausar automaticamente quando o jogo perder foco sem minimizar (ex.: Alt-Tab rápido).
    #[serde(default)]
    pub pause_on_focus_loss: bool,
    pub allow_software_h264: bool,
    pub ultrawide_16_9_crop: bool,
    pub audio: AudioMixConfig,
    /// Chaves normalizadas (caminho canônico ou `uwp:<pacote>`) autorizadas explicitamente.
    pub allowlist: Vec<String>,
    /// Chaves normalizadas ou nomes de executáveis bloqueados pelo usuário (sempre vencem allowlist).
    pub blocklist: Vec<String>,
    /// Jogos reconhecidos localmente ou confirmados previamente pelo usuário.
    pub known_catalog: Vec<CatalogGameRule>,
    /// Campos JSON desconhecidos (inclusive objetos aninhados) preservados ao salvar
    /// em builds offline ou versões anteriores (Spec §6.5).
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            revision: 1,
            buffer_root: default_buffer_root(),
            export_root: default_export_root(),
            max_width: DEFAULT_MAX_WIDTH,
            max_height: DEFAULT_MAX_HEIGHT,
            fps: DEFAULT_FPS,
            video_bitrate_bps: DEFAULT_VIDEO_BITRATE_BPS,
            aac_bitrate_bps: DEFAULT_AAC_BITRATE_BPS,
            retention_secs: DEFAULT_RETENTION_SECS,
            max_buffer_bytes: DEFAULT_MAX_BUFFER_BYTES,
            min_free_reserve_bytes: DEFAULT_MIN_FREE_RESERVE_BYTES,
            pause_resource_release_ms: DEFAULT_PAUSE_RESOURCE_RELEASE_MS,
            stability_ms: DEFAULT_STABILITY_MS,
            reconcile_interval_ms: DEFAULT_RECONCILE_INTERVAL_MS,
            strict_mode: false,
            auto_record_on_start: false,
            pause_when_minimized: true,
            pause_on_focus_loss: false,
            allow_software_h264: false,
            ultrawide_16_9_crop: false,
            audio: AudioMixConfig::default(),
            allowlist: Vec::new(),
            blocklist: Vec::new(),
            known_catalog: Vec::new(),
            extra: serde_json::Map::new(),
        }
    }
}

fn default_buffer_root() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(local).join("Izanagi").join("Buffer")
    } else {
        PathBuf::from("C:\\Izanagi\\Buffer")
    }
}

fn default_export_root() -> PathBuf {
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        PathBuf::from(profile).join("Videos").join("IzanagiClips")
    } else {
        PathBuf::from("C:\\Izanagi\\Clips")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigPatch {
    pub buffer_root: Option<PathBuf>,
    pub export_root: Option<PathBuf>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub fps: Option<u32>,
    pub video_bitrate_bps: Option<u64>,
    pub aac_bitrate_bps: Option<u64>,
    pub retention_secs: Option<u64>,
    pub max_buffer_bytes: Option<u64>,
    pub min_free_reserve_bytes: Option<u64>,
    pub pause_resource_release_ms: Option<u64>,
    pub stability_ms: Option<u64>,
    pub strict_mode: Option<bool>,
    pub auto_record_on_start: Option<bool>,
    #[serde(default)]
    pub pause_when_minimized: Option<bool>,
    #[serde(default)]
    pub pause_on_focus_loss: Option<bool>,
    pub allow_software_h264: Option<bool>,
    pub ultrawide_16_9_crop: Option<bool>,
    pub audio: Option<AudioMixConfig>,
    pub allowlist: Option<Vec<String>>,
    pub blocklist: Option<Vec<String>>,
    pub known_catalog: Option<Vec<CatalogGameRule>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    RevisionConflict { expected: u64, actual: u64 },
    InvalidDimensions { width: u32, height: u32 },
    InvalidFps(u32),
    InvalidBitrate { field: &'static str, value: u64 },
    InvalidRetentionSecs(u64),
    InvalidBufferCapBytes(u64),
    InvalidFreeReserveBytes(u64),
    InvalidPauseTimeoutMs(u64),
    InvalidStabilityMs(u64),
    InvalidReconcileIntervalMs(u64),
    InvalidAudioGain { channel: &'static str },
    UnsafePath { field: &'static str, reason: String },
    ExportInsideBuffer,
    Io(String),
    Parse(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RevisionConflict { expected, actual } => write!(
                f,
                "conflito de revisão de configuração: esperado {expected}, atual {actual}"
            ),
            Self::InvalidDimensions { width, height } => {
                write!(f, "dimensões inválidas (devem ser pares e válidas): {width}x{height}")
            }
            Self::InvalidFps(fps) => write!(f, "FPS fora do intervalo permitido (15..=120): {fps}"),
            Self::InvalidBitrate { field, value } => {
                write!(f, "bitrate inválido em {field}: {value} bps")
            }
            Self::InvalidRetentionSecs(s) => write!(f, "retenção inválida: {s} s"),
            Self::InvalidBufferCapBytes(b) => write!(f, "teto do buffer inválido: {b} bytes"),
            Self::InvalidFreeReserveBytes(b) => {
                write!(f, "piso de espaço livre inválido: {b} bytes")
            }
            Self::InvalidPauseTimeoutMs(ms) => {
                write!(f, "prazo de liberação em pausa inválido: {ms} ms")
            }
            Self::InvalidStabilityMs(ms) => {
                write!(f, "tempo mínimo de estabilidade inválido: {ms} ms")
            }
            Self::InvalidReconcileIntervalMs(ms) => {
                write!(f, "intervalo de reconciliação inválido: {ms} ms")
            }
            Self::InvalidAudioGain { channel } => {
                write!(f, "ganho de áudio inválido para {channel}")
            }
            Self::UnsafePath { field, reason } => {
                write!(f, "caminho inválido em {field}: {reason}")
            }
            Self::ExportInsideBuffer => {
                write!(f, "diretório de exportação não pode ficar dentro do diretório do buffer")
            }
            Self::Io(msg) => write!(f, "erro de E/S na configuração: {msg}"),
            Self::Parse(msg) => write!(f, "erro ao ler JSON de configuração: {msg}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Estimativa de orçamento de armazenamento conforme seção 7.3.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageEstimate {
    pub bytes_per_second: u64,
    pub desired_retention_secs: u64,
    pub estimated_retention_bytes: u64,
    pub estimated_retention_gb_decimal: f64,
    pub effective_budget_bytes: u64,
    pub effective_duration_secs: u64,
}

impl AppConfig {
    /// Normaliza caminhos e listas de regras (sem duplicatas, minúsculas e separadores padronizados).
    pub fn normalize(&mut self) {
        if self.audio.mic_gain.is_finite() && self.audio.mic_gain > 2. {
            self.audio.mic_gain = 2.;
        }
        self.buffer_root = sanitize_root_path(&self.buffer_root);
        self.export_root = sanitize_root_path(&self.export_root);
        self.allowlist = normalize_rule_list(&self.allowlist);
        self.blocklist = normalize_rule_list(&self.blocklist);

        let mut seen = BTreeSet::new();
        let mut deduped = Vec::with_capacity(self.known_catalog.len());
        for mut entry in self.known_catalog.drain(..) {
            entry.exe_key = normalize_exe_key(&entry.exe_key);
            if !entry.exe_key.is_empty() && seen.insert(entry.exe_key.clone()) {
                deduped.push(entry);
            }
        }
        self.known_catalog = deduped;
    }

    /// Indica se a mudança entre duas configurações exige recriar o pipeline de mídia ou
    /// alternar o volume do buffer (evitando interromper sessão/run ativos quando apenas regras
    /// de detecção, export_root, retenção ou opções de pausa mudam).
    pub fn affects_active_media_pipeline(&self, other: &Self) -> bool {
        self.buffer_root != other.buffer_root
            || self.max_width != other.max_width
            || self.max_height != other.max_height
            || self.fps != other.fps
            || self.video_bitrate_bps != other.video_bitrate_bps
            || self.aac_bitrate_bps != other.aac_bitrate_bps
            || self.ultrawide_16_9_crop != other.ultrawide_16_9_crop
            || self.allow_software_h264 != other.allow_software_h264
            || self.audio.microphone_enabled != other.audio.microphone_enabled
    }

    /// Valida todos os limites, ganhos e restrições de diretório da spec (seções 1, 5, 7.1 e 7.3).
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.max_width == 0
            || self.max_height == 0
            || self.max_width % 2 != 0
            || self.max_height % 2 != 0
            || self.max_width > 3840
            || self.max_height > 2160
        {
            return Err(ConfigError::InvalidDimensions {
                width: self.max_width,
                height: self.max_height,
            });
        }

        if !(15..=120).contains(&self.fps) {
            return Err(ConfigError::InvalidFps(self.fps));
        }

        if !(1_000_000..=100_000_000).contains(&self.video_bitrate_bps) {
            return Err(ConfigError::InvalidBitrate {
                field: "video_bitrate_bps",
                value: self.video_bitrate_bps,
            });
        }

        if !(64_000..=320_000).contains(&self.aac_bitrate_bps) {
            return Err(ConfigError::InvalidBitrate {
                field: "aac_bitrate_bps",
                value: self.aac_bitrate_bps,
            });
        }

        // Retenção mínima de 1 min e máxima de 24 h.
        if !(60..=86_400).contains(&self.retention_secs) {
            return Err(ConfigError::InvalidRetentionSecs(self.retention_secs));
        }

        // Teto mínimo de 500 MB decimais.
        if self.max_buffer_bytes < 500_000_000 {
            return Err(ConfigError::InvalidBufferCapBytes(self.max_buffer_bytes));
        }

        // Reserva livre mínima de 500 MB decimais.
        if self.min_free_reserve_bytes < 500_000_000 {
            return Err(ConfigError::InvalidFreeReserveBytes(
                self.min_free_reserve_bytes,
            ));
        }

        if !(1_000..=600_000).contains(&self.pause_resource_release_ms) {
            return Err(ConfigError::InvalidPauseTimeoutMs(
                self.pause_resource_release_ms,
            ));
        }

        if !(250..=10_000).contains(&self.stability_ms) {
            return Err(ConfigError::InvalidStabilityMs(self.stability_ms));
        }

        if !(200..=10_000).contains(&self.reconcile_interval_ms) {
            return Err(ConfigError::InvalidReconcileIntervalMs(
                self.reconcile_interval_ms,
            ));
        }

        validate_gain("game", self.audio.game_gain)?;
        validate_gain("discord", self.audio.discord_gain)?;
        validate_gain("mic", self.audio.mic_gain)?;

        validate_local_root("buffer_root", &self.buffer_root)?;
        validate_local_root("export_root", &self.export_root)?;

        if is_same_or_nested_path(&self.export_root, &self.buffer_root) {
            return Err(ConfigError::ExportInsideBuffer);
        }

        Ok(())
    }

    /// Aplica um patch com controle otimista de revisão (`expected_revision`).
    pub fn apply_patch(
        &mut self,
        expected_revision: u64,
        patch: ConfigPatch,
    ) -> Result<u64, ConfigError> {
        if self.revision != expected_revision {
            return Err(ConfigError::RevisionConflict {
                expected: expected_revision,
                actual: self.revision,
            });
        }

        let mut candidate = self.clone();
        if let Some(v) = patch.buffer_root {
            candidate.buffer_root = v;
        }
        if let Some(v) = patch.export_root {
            candidate.export_root = v;
        }
        if let Some(v) = patch.max_width {
            candidate.max_width = v;
        }
        if let Some(v) = patch.max_height {
            candidate.max_height = v;
        }
        if let Some(v) = patch.fps {
            candidate.fps = v;
        }
        if let Some(v) = patch.video_bitrate_bps {
            candidate.video_bitrate_bps = v;
        }
        if let Some(v) = patch.aac_bitrate_bps {
            candidate.aac_bitrate_bps = v;
        }
        if let Some(v) = patch.retention_secs {
            candidate.retention_secs = v;
        }
        if let Some(v) = patch.max_buffer_bytes {
            candidate.max_buffer_bytes = v;
        }
        if let Some(v) = patch.min_free_reserve_bytes {
            candidate.min_free_reserve_bytes = v;
        }
        if let Some(v) = patch.pause_resource_release_ms {
            candidate.pause_resource_release_ms = v;
        }
        if let Some(v) = patch.stability_ms {
            candidate.stability_ms = v;
        }
        if let Some(v) = patch.strict_mode {
            candidate.strict_mode = v;
        }
        if let Some(v) = patch.auto_record_on_start {
            candidate.auto_record_on_start = v;
        }
        if let Some(v) = patch.pause_when_minimized {
            candidate.pause_when_minimized = v;
        }
        if let Some(v) = patch.pause_on_focus_loss {
            candidate.pause_on_focus_loss = v;
        }
        if let Some(v) = patch.allow_software_h264 {
            candidate.allow_software_h264 = v;
        }
        if let Some(v) = patch.ultrawide_16_9_crop {
            candidate.ultrawide_16_9_crop = v;
        }
        if let Some(mut v) = patch.audio {
            // Preserva campos desconhecidos já presentes em `audio` ao aplicar patch da UI offline.
            if !self.audio.extra.is_empty() {
                let mut merged = self.audio.extra.clone();
                for (k, val) in v.extra {
                    merged.insert(k, val);
                }
                v.extra = merged;
            }
            candidate.audio = v;
        }
        if let Some(v) = patch.allowlist {
            candidate.allowlist = v;
        }
        if let Some(v) = patch.blocklist {
            candidate.blocklist = v;
        }
        if let Some(v) = patch.known_catalog {
            candidate.known_catalog = v;
        }

        candidate.normalize();
        candidate.validate()?;
        candidate.revision = self.revision.saturating_add(1);
        *self = candidate;
        Ok(self.revision)
    }

    /// Calcula a estimativa de armazenamento conforme a fórmula exata da seção 7.3.
    pub fn estimate_storage_budget(
        &self,
        managed_bytes: u64,
        free_bytes: u64,
        jpeg_avg_bytes: u64,
        thumb_interval_secs: u64,
    ) -> StorageEstimate {
        let total_aac_bps = self
            .aac_bitrate_bps
            .saturating_mul(DEFAULT_AAC_STREAM_COUNT);
        let total_bps = u128::from(self.video_bitrate_bps) + u128::from(total_aac_bps);
        // (video_bps + soma_aac_bps) / 8 * 1,02 = total_bps * 102 / 800
        let media_bytes_per_sec = (total_bps * 102) / 800;
        let thumb_bytes_per_sec = if thumb_interval_secs > 0 {
            u128::from(jpeg_avg_bytes) / u128::from(thumb_interval_secs)
        } else {
            0
        };

        let bytes_per_second = (media_bytes_per_sec + thumb_bytes_per_sec)
            .min(u128::from(u64::MAX)) as u64;

        let estimated_retention_bytes = u128::from(bytes_per_second)
            .saturating_mul(u128::from(self.retention_secs))
            .min(u128::from(u64::MAX)) as u64;

        let estimated_retention_gb_decimal =
            (estimated_retention_bytes as f64) / (GB_DECIMAL as f64);

        let available_after_reserve = u128::from(managed_bytes)
            .saturating_add(u128::from(free_bytes))
            .saturating_sub(u128::from(self.min_free_reserve_bytes));
        let effective_budget_bytes = available_after_reserve
            .min(u128::from(self.max_buffer_bytes))
            .min(u128::from(u64::MAX)) as u64;

        let effective_duration_secs = if bytes_per_second > 0 {
            (effective_budget_bytes / bytes_per_second).min(self.retention_secs)
        } else {
            0
        };

        StorageEstimate {
            bytes_per_second,
            desired_retention_secs: self.retention_secs,
            estimated_retention_bytes,
            estimated_retention_gb_decimal,
            effective_budget_bytes,
            effective_duration_secs,
        }
    }

    /// Persiste a configuração em JSON de forma atômica (arquivo temporário + `sync_all` + rename).
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| ConfigError::Io(e.to_string()))?;
        }

        let payload = serde_json::to_vec_pretty(self)
            .map_err(|e| ConfigError::Parse(e.to_string()))?;

        let tmp_name = format!(
            ".{}.tmp",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("config.json")
        );
        let tmp_path = path.with_file_name(tmp_name);

        {
            let mut file =
                fs::File::create(&tmp_path).map_err(|e| ConfigError::Io(e.to_string()))?;
            file.write_all(&payload)
                .map_err(|e| ConfigError::Io(e.to_string()))?;
            file.sync_all()
                .map_err(|e| ConfigError::Io(e.to_string()))?;
        }

        replace_file_atomic(&tmp_path, path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            ConfigError::Io(e.to_string())
        })
    }

    /// Carrega e valida a configuração persistida em JSON.
    pub fn load_from_file(path: &Path) -> Result<Self, ConfigError> {
        let raw = fs::read(path).map_err(|e| ConfigError::Io(e.to_string()))?;
        let mut cfg: Self =
            serde_json::from_slice(&raw).map_err(|e| ConfigError::Parse(e.to_string()))?;
        cfg.normalize();
        cfg.validate()?;
        Ok(cfg)
    }
}

fn sanitize_root_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let trimmed = raw
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim();
    if trimmed.is_empty() {
        return PathBuf::new();
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return PathBuf::from(format!("{trimmed}\\"));
    }
    PathBuf::from(trimmed)
}

#[cfg(windows)]
fn replace_file_atomic(tmp_path: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let src: Vec<u16> = tmp_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    let mut last_err = None;
    for attempt in 0..5 {
        let res = unsafe { MoveFileExW(PCWSTR(src.as_ptr()), PCWSTR(dst.as_ptr()), flags) };
        match res {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    format!("MoveFileExW falhou (tentativa {}): {err}", attempt + 1),
                ));
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::Other,
            "falha desconhecida ao substituir arquivo de configuração",
        )
    }))
}

#[cfg(not(windows))]
fn replace_file_atomic(tmp_path: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(tmp_path, target)
}

fn validate_gain(channel: &'static str, gain: f32) -> Result<(), ConfigError> {
    if !gain.is_finite() || !(0.0..=4.0).contains(&gain) {
        return Err(ConfigError::InvalidAudioGain { channel });
    }
    Ok(())
}

fn validate_local_root(field: &'static str, path: &Path) -> Result<(), ConfigError> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return Err(ConfigError::UnsafePath {
            field,
            reason: "caminho vazio".to_string(),
        });
    }

    // Rejeita caminhos remotos UNC (`\\server\share` ou `//server/share`).
    if (raw.starts_with("\\\\") && !raw.starts_with("\\\\?\\")) || raw.starts_with("//") {
        return Err(ConfigError::UnsafePath {
            field,
            reason: "caminho remoto UNC não é permitido".to_string(),
        });
    }

    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(ConfigError::UnsafePath {
                field,
                reason: "travessia '..' não é permitida".to_string(),
            });
        }
    }

    // Exige caminho absoluto (drive local no Windows ou raiz POSIX em testes).
    let has_windows_drive = raw.len() >= 3
        && raw.as_bytes()[0].is_ascii_alphabetic()
        && raw.as_bytes()[1] == b':'
        && (raw.as_bytes()[2] == b'\\' || raw.as_bytes()[2] == b'/');
    if !path.is_absolute() && !has_windows_drive {
        return Err(ConfigError::UnsafePath {
            field,
            reason: "caminho deve ser absoluto".to_string(),
        });
    }

    Ok(())
}

fn normalize_comparable_path(path: &Path) -> String {
    let mut s = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    if let Some(stripped) = s.strip_prefix("\\\\?\\") {
        s = stripped.to_string();
    }
    while s.ends_with('\\') && s.len() > 3 {
        s.pop();
    }
    s
}

fn is_same_or_nested_path(candidate: &Path, parent: &Path) -> bool {
    let cand = normalize_comparable_path(candidate);
    let par = normalize_comparable_path(parent);
    if cand == par {
        return true;
    }
    if let Some(rest) = cand.strip_prefix(&par) {
        rest.starts_with('\\')
    } else {
        false
    }
}

fn normalize_rule_list(items: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let normalized = normalize_exe_key(item);
        if !normalized.is_empty() && seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_matches_section_7_3_example() {
        let cfg = AppConfig::default();
        cfg.validate().expect("perfil inicial deve ser válido");

        let est = cfg.estimate_storage_budget(
            0,
            50 * GB_DECIMAL,
            DEFAULT_ESTIMATED_JPEG_BYTES,
            DEFAULT_THUMBNAIL_INTERVAL_SECS,
        );
        // 12 Mbit/s + 4*128 kbit/s = 12_512_000 bps -> /8*1.02 = 1_595_280 + 4_000 = 1_599_280 B/s
        assert_eq!(est.bytes_per_second, 1_599_280);
        // 1_599_280 * 7200 = 11_514_816_000 (~11,51 GB decimais em 2 h)
        assert_eq!(est.estimated_retention_bytes, 11_514_816_000);
        assert_eq!(est.effective_budget_bytes, 15 * GB_DECIMAL);
        assert_eq!(est.effective_duration_secs, 7_200);
    }

    #[test]
    fn rejects_export_inside_buffer_and_unc_paths() {
        let mut cfg = AppConfig::default();
        cfg.buffer_root = PathBuf::from("C:\\Izanagi\\Buffer");
        cfg.export_root = PathBuf::from("C:\\Izanagi\\Buffer\\Exports");
        assert_eq!(cfg.validate(), Err(ConfigError::ExportInsideBuffer));

        cfg.export_root = PathBuf::from("\\\\nas\\share\\clips");
        assert!(matches!(
            cfg.validate(),
            Err(ConfigError::UnsafePath {
                field: "export_root",
                ..
            })
        ));
    }

    #[test]
    fn preserves_unknown_nested_fields_and_legacy_pause_defaults() {
        let legacy_with_future = serde_json::json!({
            "revision": 3,
            "buffer_root": "C:\\Izanagi\\Buffer",
            "export_root": "C:\\Izanagi\\Clips",
            "max_width": 1920,
            "max_height": 1080,
            "fps": 60,
            "video_bitrate_bps": 12000000,
            "aac_bitrate_bps": 128000,
            "retention_secs": 7200,
            "max_buffer_bytes": 15000000000u64,
            "min_free_reserve_bytes": 2000000000u64,
            "pause_resource_release_ms": 10000,
            "stability_ms": 750,
            "reconcile_interval_ms": 1000,
            "strict_mode": false,
            "auto_record_on_start": true,
            "allow_software_h264": false,
            "ultrawide_16_9_crop": false,
            "audio": {
                "game_gain": 1.0,
                "discord_gain": 1.0,
                "mic_gain": 1.0,
                "game_muted": false,
                "discord_muted": false,
                "mic_muted": false,
                "microphone_enabled": false,
                "future_dsp": { "noise_gate_db": -42, "enabled": true }
            },
            "allowlist": [],
            "blocklist": [],
            "known_catalog": [],
            "future_cloud": {
                "drive_folder_id": "fld-123",
                "nested": { "auto_upload": true, "tags": ["clip", "fps"] }
            },
            "ui_theme_version": 2
        });

        let mut cfg: AppConfig =
            serde_json::from_value(legacy_with_future).expect("carregar JSON legado com extras");
        // Campos de pausa ausentes assumem defaults legados.
        assert!(cfg.pause_when_minimized);
        assert!(!cfg.pause_on_focus_loss);

        // Patch parcial preserva extras tanto no topo quanto dentro de `audio`.
        let mut patched_audio = AudioMixConfig::default();
        patched_audio.game_gain = 0.75;
        let rev = cfg
            .apply_patch(
                3,
                ConfigPatch {
                    fps: Some(30),
                    pause_when_minimized: Some(false),
                    pause_on_focus_loss: Some(true),
                    audio: Some(patched_audio),
                    ..Default::default()
                },
            )
            .expect("patch válido");
        assert_eq!(rev, 4);
        assert!(!cfg.pause_when_minimized);
        assert!(cfg.pause_on_focus_loss);

        let serialized = serde_json::to_value(&cfg).expect("serializar config");
        assert_eq!(serialized["ui_theme_version"], 2);
        assert_eq!(serialized["future_cloud"]["drive_folder_id"], "fld-123");
        assert_eq!(
            serialized["future_cloud"]["nested"]["auto_upload"],
            serde_json::Value::Bool(true)
        );
        assert_eq!(
            serialized["audio"]["future_dsp"]["noise_gate_db"],
            serde_json::json!(-42)
        );
        assert_eq!(serialized["pause_when_minimized"], false);
        assert_eq!(serialized["pause_on_focus_loss"], true);
    }
}
