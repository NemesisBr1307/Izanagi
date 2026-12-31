use crate::engine::actor::BreakReason;
use crate::detect::rules::normalize_exe_key;
use crate::media::AudioTrimMap;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;

pub const MIGRATION_001_SQL: &str = include_str!("../../migrations/001_initial.sql");

/// Paleta determinística de alto contraste para distinguir jogos na timeline (seção 10).
const GAME_COLOR_PALETTE: &[u32] = &[
    0xE63946, 0x2A9D8F, 0xE9C46A, 0x457B9D, 0xF4A261, 0x8338EC, 0x3A86FF, 0xFF006E, 0x06D6A0,
    0xFB5607, 0x118AB2, 0x9B5DE5, 0x00BBF9, 0xF15BB5, 0x8AC926, 0xFFBE0B,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    Sqlite(String),
    Io(String),
    Media(String),
    VolumeOffline(String),
    UnsafePath(String),
    InvalidState(String),
    NotFound(String),
    Expired(String),
    FragmentTooLarge { actual: u64, max: u64 },
    StoragePressure(String),
    IntegrityFailure(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(m) => write!(f, "erro SQLite: {m}"),
            Self::Io(m) => write!(f, "erro de E/S no armazenamento: {m}"),
            Self::Media(m) => write!(f, "erro de mídia BMFF: {m}"),
            Self::VolumeOffline(m) => write!(f, "volume indisponível/desconectado: {m}"),
            Self::UnsafePath(m) => write!(f, "caminho inseguro rejeitado: {m}"),
            Self::InvalidState(m) => write!(f, "transição ou estado inválido: {m}"),
            Self::NotFound(m) => write!(f, "registro não encontrado: {m}"),
            Self::Expired(m) => write!(f, "segmento ou plano expirado: {m}"),
            Self::FragmentTooLarge { actual, max } => write!(
                f,
                "fragmento excede o limite máximo ({actual} bytes > {max} bytes)"
            ),
            Self::StoragePressure(m) => write!(f, "pressão de armazenamento: {m}"),
            Self::IntegrityFailure(m) => write!(f, "falha de integridade do índice: {m}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err.to_string())
    }
}

impl From<crate::media::MediaError> for StoreError {
    fn from(err: crate::media::MediaError) -> Self {
        Self::Media(err.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionDbState {
    Recording,
    Paused,
    Closed,
    Interrupted,
}

impl SessionDbState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Paused => "paused",
            Self::Closed => "closed",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn from_str(s: &str) -> Result<Self, StoreError> {
        match s {
            "recording" => Ok(Self::Recording),
            "paused" => Ok(Self::Paused),
            "closed" => Ok(Self::Closed),
            "interrupted" => Ok(Self::Interrupted),
            other => Err(StoreError::InvalidState(format!(
                "estado de sessão desconhecido: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SegmentDbState {
    Writing,
    Ready,
    Deleting,
    Lost,
}

impl SegmentDbState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Writing => "writing",
            Self::Ready => "ready",
            Self::Deleting => "deleting",
            Self::Lost => "lost",
        }
    }

    pub fn from_str(s: &str) -> Result<Self, StoreError> {
        match s {
            "writing" => Ok(Self::Writing),
            "ready" => Ok(Self::Ready),
            "deleting" => Ok(Self::Deleting),
            "lost" => Ok(Self::Lost),
            other => Err(StoreError::InvalidState(format!(
                "estado de segmento desconhecido: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportDbState {
    Planning,
    AwaitingTail,
    Queued,
    Remuxing,
    LocalReady,
    Failed,
    Cancelled,
}

impl ExportDbState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::AwaitingTail => "awaiting_tail",
            Self::Queued => "queued",
            Self::Remuxing => "remuxing",
            Self::LocalReady => "local_ready",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_str(s: &str) -> Result<Self, StoreError> {
        match s {
            "planning" => Ok(Self::Planning),
            "awaiting_tail" => Ok(Self::AwaitingTail),
            "queued" => Ok(Self::Queued),
            "remuxing" => Ok(Self::Remuxing),
            "local_ready" => Ok(Self::LocalReady),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(StoreError::InvalidState(format!(
                "estado de export desconhecido: {other}"
            ))),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::LocalReady | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportMode {
    Mixed,
    Editing,
}

impl ExportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mixed => "mixed",
            Self::Editing => "editing",
        }
    }

    pub fn from_str(raw: &str) -> Result<Self, StoreError> {
        match raw {
            "mixed" => Ok(Self::Mixed),
            "editing" => Ok(Self::Editing),
            other => Err(StoreError::InvalidState(format!(
                "modo de exportação desconhecido: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameRecord {
    pub game_id: i64,
    pub exe_key: String,
    pub display_name: String,
    pub color_rgb: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSessionParams {
    pub game_id: i64,
    pub root_path: String,
    pub init_path: String,
    pub init_bytes: u64,
    pub started_utc_ms: i64,
    pub qpc_origin: i64,
    pub qpc_frequency: i64,
    pub width: u32,
    pub height: u32,
    pub config_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub session_id: i64,
    pub game_id: i64,
    pub root_path: String,
    pub init_path: String,
    pub init_bytes: u64,
    pub started_utc_ms: i64,
    pub ended_utc_ms: Option<i64>,
    pub qpc_origin: i64,
    pub qpc_frequency: i64,
    pub state: SessionDbState,
    pub end_reason: Option<String>,
    pub width: u32,
    pub height: u32,
    pub config_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReserveSegmentParams {
    pub session_id: i64,
    pub seq: u32,
    pub run_no: u32,
    pub break_reason: BreakReason,
    pub provisional_start_ms: u64,
    pub provisional_end_ms: u64,
    pub provisional_start_utc_ms: i64,
    pub provisional_end_utc_ms: i64,
    pub rel_path: String,
    pub source_mask: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareSegmentParams {
    pub segment_id: i64,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub size_bytes: u64,
    pub checksum: String,
    pub source_mask: u8,
    pub audio_trims: AudioTrimMap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewThumbnailParams {
    pub timestamp_ms: u64,
    pub rel_path: String,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentRecord {
    pub segment_id: i64,
    pub session_id: i64,
    pub seq: u32,
    pub run_no: u32,
    pub break_reason: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub rel_path: String,
    pub size_bytes: u64,
    pub checksum: Option<String>,
    pub source_mask: u8,
    pub audio_trim_json: Option<String>,
    pub metadata_version: i32,
    pub state: SegmentDbState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateExportPlanParams {
    pub request_key: String,
    pub plan_id: String,
    pub session_id: i64,
    pub game_name: String,
    pub in_ms: u64,
    pub out_ms: u64,
    pub actual_in_ms: Option<u64>,
    pub actual_out_ms: Option<u64>,
    pub mode: ExportMode,
    pub local_path: String,
    pub created_utc_ms: i64,
    pub expires_utc_ms: i64,
    pub segment_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSaveLastParams {
    pub request_key: String,
    pub session_id: i64,
    pub game_name: String,
    pub in_ms: u64,
    pub out_ms: u64,
    pub mode: ExportMode,
    pub local_path: String,
    pub created_utc_ms: i64,
    pub ready_segment_ids: Vec<i64>,
    pub tail_snapshot_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportRecord {
    pub export_id: i64,
    pub request_key: String,
    pub session_id: Option<i64>,
    pub game_name: String,
    pub in_ms: u64,
    pub out_ms: u64,
    pub mode: String,
    pub local_path: String,
    pub state: ExportDbState,
    pub plan_id: Option<String>,
    pub expires_utc_ms: Option<i64>,
    pub tail_snapshot_path: Option<String>,
}

/// Detalhes completos do resultado/metadados de um job de exportação (B8 / Lote 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOutcomeRecord {
    pub export: ExportRecord,
    pub actual_in_ms: Option<u64>,
    pub actual_out_ms: Option<u64>,
    pub local_size_bytes: Option<u64>,
    pub local_checksum: Option<String>,
    pub error_code: Option<String>,
    /// Caminhos reais gravados em disco (1 arquivo ou `_part01`/`_part02` quando dividido).
    #[serde(default)]
    pub output_paths: Vec<String>,
    /// Estado remoto separado do resultado local (`off`, `pending`, `uploading`, etc.).
    #[serde(default = "default_upload_state_off")]
    pub upload_state: String,
    #[serde(default)]
    pub created_utc_ms: i64,
    #[serde(default)]
    pub updated_utc_ms: i64,
}

fn default_upload_state_off() -> String {
    "off".to_string()
}

impl ExportOutcomeRecord {
    /// Retorna a lista de caminhos reais para exibição na UI e ação "Mostrar no Explorer".
    pub fn resolved_output_paths(&self) -> Vec<String> {
        if !self.output_paths.is_empty() {
            return self.output_paths.clone();
        }
        resolve_existing_export_paths_from_base(&self.export.local_path, self.export.state)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletingSegment {
    pub segment_id: i64,
    pub session_id: i64,
    pub root_path: String,
    pub rel_path: String,
    pub size_bytes: u64,
    pub thumbnail_rel_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCleanupTarget {
    pub session_id: i64,
    pub root_path: String,
    pub init_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineCursor {
    pub start_utc_ms: i64,
    pub segment_id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbnailCursor {
    pub timestamp_ms: u64,
    pub thumbnail_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbnailRecord {
    pub thumbnail_id: i64,
    pub segment_id: i64,
    pub session_id: i64,
    pub timestamp_ms: u64,
    pub rel_path: String,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
}

/// Entrada enriquecida de um segmento `ready` retornada na paginação da linha do tempo (B9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineSegmentEntry {
    pub segment: SegmentRecord,
    pub game_id: i64,
    pub exe_key: String,
    pub game_display_name: String,
    pub game_color_rgb: u32,
    pub session_state: SessionDbState,
    pub width: u32,
    pub height: u32,
}

/// Página determinística de segmentos `ready` ordenados por `(start_utc_ms, segment_id)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelinePage {
    pub items: Vec<TimelineSegmentEntry>,
    pub next_cursor: Option<TimelineCursor>,
    pub has_more: bool,
}

/// Escritor serial do índice SQLite em modo WAL com chaves estrangeiras ativas (seção 7.1).
pub struct StoreIndex {
    conn: Connection,
}

impl StoreIndex {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| StoreError::Io(e.to_string()))?;
        }
        let conn = Connection::open(path)?;
        Self::init_connection(conn)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init_connection(conn)
    }

    /// Abre uma conexão somente-leitura para consultas independentes (`MediaReader`) sem
    /// disputar o mutex de escrita do motor principal nem executar migrações.
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags)?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA busy_timeout = 3000;",
        )?;
        Ok(Self { conn })
    }

    fn init_connection(conn: Connection) -> Result<Self, StoreError> {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;",
        )?;

        migrate(&conn)?;

        // Reafirma PRAGMAs de sessão após migração.
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = FULL;",
        )?;

        Ok(Self { conn })
    }

    pub fn user_version(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("PRAGMA user_version;", [], |row| row.get(0))?)
    }

    pub fn journal_mode(&self) -> Result<String, StoreError> {
        Ok(self
            .conn
            .query_row("PRAGMA journal_mode;", [], |row| row.get(0))?)
    }

    pub fn foreign_keys_enabled(&self) -> Result<bool, StoreError> {
        let v: i64 = self
            .conn
            .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))?;
        Ok(v == 1)
    }

    pub fn quick_check(&self) -> Result<(), StoreError> {
        let status: String = self
            .conn
            .query_row("PRAGMA quick_check;", [], |row| row.get(0))?;
        if status.eq_ignore_ascii_case("ok") {
            Ok(())
        } else {
            Err(StoreError::IntegrityFailure(status))
        }
    }

    /// Checkpoint PASSIVE fora do caminho crítico de captura (seção 7.1).
    pub fn checkpoint_passive(&self) -> Result<(), StoreError> {
        self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        Ok(())
    }

    pub(crate) fn rename_catalog_game(
        &self,
        exe_key: &str,
        display_name: &str,
    ) -> Result<(), StoreError> {
        if !display_name.trim().is_empty() {
            self.conn.execute(
                "UPDATE games SET display_name=?1 WHERE exe_key=?2 AND display_name<>?1",
                params![display_name.trim(), normalize_exe_key(exe_key)],
            )?;
        }
        Ok(())
    }

    /// Insere ou recupera jogo com cor determinística por `exe_key` e resolução de colisões na paleta.
    pub fn upsert_game(
        &mut self,
        exe_key: &str,
        display_name: &str,
    ) -> Result<GameRecord, StoreError> {
        let normalized = normalize_exe_key(exe_key);
        if normalized.is_empty() {
            return Err(StoreError::InvalidState(
                "exe_key vazio ao registrar jogo".to_string(),
            ));
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(mut existing) = tx
            .query_row(
                "SELECT game_id, exe_key, display_name, color_rgb FROM games WHERE exe_key = ?1",
                params![normalized],
                |row| {
                    Ok(GameRecord {
                        game_id: row.get(0)?,
                        exe_key: row.get(1)?,
                        display_name: row.get(2)?,
                        color_rgb: row.get::<_, i64>(3)? as u32,
                    })
                },
            )
            .optional()?
        {
            if !display_name.trim().is_empty() && existing.display_name != display_name {
                tx.execute(
                    "UPDATE games SET display_name=?1 WHERE game_id=?2",
                    params![display_name, existing.game_id],
                )?;
                existing.display_name = display_name.to_owned();
            }
            tx.commit()?;
            return Ok(existing);
        }

        let mut used_colors = HashSet::new();
        {
            let mut stmt = tx.prepare("SELECT color_rgb FROM games")?;
            let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
            for c in rows {
                used_colors.insert(c? as u32);
            }
        }

        let color_rgb = pick_deterministic_color(&normalized, &used_colors);
        tx.execute(
            "INSERT INTO games (exe_key, display_name, color_rgb) VALUES (?1, ?2, ?3)",
            params![normalized, display_name, i64::from(color_rgb)],
        )?;
        let game_id = tx.last_insert_rowid();
        tx.commit()?;

        Ok(GameRecord {
            game_id,
            exe_key: normalized,
            display_name: display_name.to_string(),
            color_rgb,
        })
    }

    pub fn create_session(
        &mut self,
        params: &NewSessionParams,
    ) -> Result<SessionRecord, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO sessions (
                game_id, root_path, init_path, init_bytes, started_utc_ms,
                qpc_origin, qpc_frequency, state, codec, width, height, config_hash
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'recording', 'avc1', ?8, ?9, ?10)",
            params![
                params.game_id,
                params.root_path,
                params.init_path,
                params.init_bytes as i64,
                params.started_utc_ms,
                params.qpc_origin,
                params.qpc_frequency,
                i64::from(params.width),
                i64::from(params.height),
                params.config_hash,
            ],
        )?;
        let session_id = tx.last_insert_rowid();
        tx.commit()?;

        Ok(SessionRecord {
            session_id,
            game_id: params.game_id,
            root_path: params.root_path.clone(),
            init_path: params.init_path.clone(),
            init_bytes: params.init_bytes,
            started_utc_ms: params.started_utc_ms,
            ended_utc_ms: None,
            qpc_origin: params.qpc_origin,
            qpc_frequency: params.qpc_frequency,
            state: SessionDbState::Recording,
            end_reason: None,
            width: params.width,
            height: params.height,
            config_hash: params.config_hash.clone(),
        })
    }

    pub fn update_session_init_bytes(
        &mut self,
        session_id: i64,
        init_bytes: u64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE sessions SET init_bytes = ?1 WHERE session_id = ?2",
            params![init_bytes as i64, session_id],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(format!("sessão {session_id}")));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn update_session_init(
        &mut self,
        session_id: i64,
        init_path: &str,
        init_bytes: u64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE sessions SET init_path = ?1, init_bytes = ?2 WHERE session_id = ?3",
            params![init_path, init_bytes as i64, session_id],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(format!("sessão {session_id}")));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn update_session_state(
        &mut self,
        session_id: i64,
        state: SessionDbState,
        ended_utc_ms: Option<i64>,
        end_reason: Option<&str>,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE sessions SET state = ?1, ended_utc_ms = COALESCE(?2, ended_utc_ms), end_reason = COALESCE(?3, end_reason)
             WHERE session_id = ?4",
            params![state.as_str(), ended_utc_ms, end_reason, session_id],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(format!("sessão {session_id}")));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_session(&self, session_id: i64) -> Result<Option<SessionRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT session_id, game_id, root_path, init_path, init_bytes, started_utc_ms,
                        ended_utc_ms, qpc_origin, qpc_frequency, state, end_reason, width, height, config_hash
                 FROM sessions WHERE session_id = ?1",
                params![session_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, i64>(11)?,
                        r.get::<_, i64>(12)?,
                        r.get::<_, String>(13)?,
                    ))
                },
            )
            .optional()?;

        match row {
            Some(t) => Ok(Some(SessionRecord {
                session_id: t.0,
                game_id: t.1,
                root_path: t.2,
                init_path: t.3,
                init_bytes: t.4 as u64,
                started_utc_ms: t.5,
                ended_utc_ms: t.6,
                qpc_origin: t.7,
                qpc_frequency: t.8,
                state: SessionDbState::from_str(&t.9)?,
                end_reason: t.10,
                width: t.11 as u32,
                height: t.12 as u32,
                config_hash: t.13,
            })),
            None => Ok(None),
        }
    }

    /// Etapa 1 de publicação (seção 7.2): reserva `seq` crescente em `state='writing'`, `metadata_version=0`.
    pub fn reserve_segment_writing(
        &mut self,
        params: &ReserveSegmentParams,
    ) -> Result<i64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let max_seq: Option<i64> = tx.query_row(
            "SELECT MAX(seq) FROM segments WHERE session_id = ?1",
            params![params.session_id],
            |r| r.get(0),
        )?;
        if let Some(prev) = max_seq {
            if i64::from(params.seq) <= prev {
                return Err(StoreError::InvalidState(format!(
                    "seq não crescente ({} <= {prev})",
                    params.seq
                )));
            }
        }

        tx.execute(
            "INSERT INTO segments (
                session_id, seq, run_no, break_reason, start_ms, end_ms,
                start_utc_ms, end_utc_ms, rel_path, size_bytes, checksum,
                source_mask, audio_trim_json, metadata_version, voice_status, state
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, NULL, ?10, NULL, 0, 'off', 'writing')",
            params![
                params.session_id,
                i64::from(params.seq),
                i64::from(params.run_no),
                params.break_reason.as_sql_str(),
                params.provisional_start_ms as i64,
                params.provisional_end_ms as i64,
                params.provisional_start_utc_ms,
                params.provisional_end_utc_ms,
                params.rel_path,
                i64::from(params.source_mask),
            ],
        )?;
        let segment_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(segment_id)
    }

    /// Etapa 3a de publicação (seção 7.2): transação de preparação mantendo `state='writing'`,
    /// validando ausência de sobreposição e 4 entradas explícitas de trim.
    pub fn prepare_segment(&mut self, params: &PrepareSegmentParams) -> Result<(), StoreError> {
        if params.size_bytes == 0 || params.checksum.len() != 64 {
            return Err(StoreError::InvalidState(
                "prepare_segment exige size_bytes > 0 e checksum SHA-256 de 64 hex chars"
                    .to_string(),
            ));
        }
        let trim_json = params.audio_trims.to_json()?;
        // Validação de ida e volta garante as 4 chaves explícitas (inclusive zeros).
        let _ = AudioTrimMap::from_json(&trim_json)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (session_id, state): (i64, String) = tx
            .query_row(
                "SELECT session_id, state FROM segments WHERE segment_id = ?1",
                params![params.segment_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("segmento {}", params.segment_id)))?;

        if state != "writing" {
            return Err(StoreError::InvalidState(format!(
                "segmento {} não está em writing (estado atual: {state})",
                params.segment_id
            )));
        }

        // Valida ausência de sobreposição com outros segmentos da mesma sessão.
        let overlap_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM segments
             WHERE session_id = ?1 AND segment_id <> ?2 AND state IN ('writing','ready')
               AND start_ms < ?4 AND end_ms > ?3",
            params![
                session_id,
                params.segment_id,
                params.start_ms as i64,
                params.end_ms as i64
            ],
            |r| r.get(0),
        )?;
        if overlap_count > 0 {
            return Err(StoreError::InvalidState(
                "sobreposição de intervalo detectada ao preparar segmento".to_string(),
            ));
        }

        tx.execute(
            "UPDATE segments
             SET start_ms = ?1, end_ms = ?2, start_utc_ms = ?3, end_utc_ms = ?4,
                 size_bytes = ?5, checksum = ?6, source_mask = ?7,
                 audio_trim_json = ?8, metadata_version = 1
             WHERE segment_id = ?9 AND state = 'writing'",
            params![
                params.start_ms as i64,
                params.end_ms as i64,
                params.start_utc_ms,
                params.end_utc_ms,
                params.size_bytes as i64,
                params.checksum,
                i64::from(params.source_mask),
                trim_json,
                params.segment_id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Etapa 3b de publicação (seção 7.2): promove `'writing' -> 'ready'`, registra miniaturas
    /// disponíveis e reserva pins para `SaveLast` (`state='awaiting_tail'`) pendentes.
    pub fn commit_segment_ready(
        &mut self,
        segment_id: i64,
        thumbnails: &[NewThumbnailParams],
        awaiting_tail_export_ids: &[i64],
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE segments SET state = 'ready' WHERE segment_id = ?1 AND state = 'writing'",
            params![segment_id],
        )?;
        if updated == 0 {
            return Err(StoreError::InvalidState(format!(
                "não foi possível promover segmento {segment_id} para ready"
            )));
        }

        for thumb in thumbnails {
            tx.execute(
                "INSERT INTO thumbnails (segment_id, timestamp_ms, rel_path, size_bytes, width, height)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    segment_id,
                    thumb.timestamp_ms as i64,
                    thumb.rel_path,
                    thumb.size_bytes as i64,
                    i64::from(thumb.width),
                    i64::from(thumb.height),
                ],
            )?;
        }

        for &export_id in awaiting_tail_export_ids {
            tx.execute(
                "INSERT OR IGNORE INTO export_segments (export_id, segment_id) VALUES (?1, ?2)",
                params![export_id, segment_id],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    pub fn get_segment(&self, segment_id: i64) -> Result<Option<SegmentRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT segment_id, session_id, seq, run_no, break_reason, start_ms, end_ms,
                        start_utc_ms, end_utc_ms, rel_path, size_bytes, checksum, source_mask,
                        audio_trim_json, metadata_version, state
                 FROM segments WHERE segment_id = ?1",
                params![segment_id],
                row_to_segment_tuple,
            )
            .optional()?;
        row.map(tuple_to_segment_record).transpose()
    }

    /// Consulta segmentos `ready` na janela UTC conforme seção 7.1 (`seg_utc`).
    pub fn query_ready_segments_in_utc_window(
        &self,
        from_utc_ms: i64,
        to_utc_ms: i64,
        cursor: Option<TimelineCursor>,
        limit: usize,
    ) -> Result<Vec<SegmentRecord>, StoreError> {
        let lim = limit.min(500) as i64;
        let mut out = Vec::new();
        if let Some(c) = cursor {
            let mut stmt = self.conn.prepare(
                "SELECT segment_id, session_id, seq, run_no, break_reason, start_ms, end_ms,
                        start_utc_ms, end_utc_ms, rel_path, size_bytes, checksum, source_mask,
                        audio_trim_json, metadata_version, state
                 FROM segments
                 WHERE state = 'ready' AND start_utc_ms < ?2 AND end_utc_ms > ?1
                   AND (start_utc_ms > ?3 OR (start_utc_ms = ?3 AND segment_id > ?4))
                 ORDER BY start_utc_ms ASC, segment_id ASC
                 LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![from_utc_ms, to_utc_ms, c.start_utc_ms, c.segment_id, lim],
                row_to_segment_tuple,
            )?;
            for r in rows {
                out.push(tuple_to_segment_record(r?)?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT segment_id, session_id, seq, run_no, break_reason, start_ms, end_ms,
                        start_utc_ms, end_utc_ms, rel_path, size_bytes, checksum, source_mask,
                        audio_trim_json, metadata_version, state
                 FROM segments
                 WHERE state = 'ready' AND start_utc_ms < ?2 AND end_utc_ms > ?1
                 ORDER BY start_utc_ms ASC, segment_id ASC
                 LIMIT ?3",
            )?;
            let rows =
                stmt.query_map(params![from_utc_ms, to_utc_ms, lim], row_to_segment_tuple)?;
            for r in rows {
                out.push(tuple_to_segment_record(r?)?);
            }
        }
        Ok(out)
    }

    pub fn list_ready_segments_for_session(
        &self,
        session_id: i64,
    ) -> Result<Vec<SegmentRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT segment_id, session_id, seq, run_no, break_reason, start_ms, end_ms,
                    start_utc_ms, end_utc_ms, rel_path, size_bytes, checksum, source_mask,
                    audio_trim_json, metadata_version, state
             FROM segments
             WHERE session_id = ?1 AND state = 'ready'
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![session_id], row_to_segment_tuple)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(tuple_to_segment_record(r?)?);
        }
        Ok(out)
    }

    /// Cria um plano `exports(state='planning')` e reserva pins atomicamente dentro de `BEGIN IMMEDIATE` (seção 8.1).
    /// Se qualquer segmento necessário já expirou (não está `ready`), retorna `StoreError::Expired` sem plano parcial.
    pub fn create_export_plan(
        &mut self,
        params: &CreateExportPlanParams,
    ) -> Result<ExportRecord, StoreError> {
        if params.out_ms <= params.in_ms {
            return Err(StoreError::InvalidState(
                "intervalo de exportação inválido (out_ms <= in_ms)".to_string(),
            ));
        }
        if params.segment_ids.is_empty() {
            return Err(StoreError::Expired(
                "nenhum segmento pronto disponível para o plano".to_string(),
            ));
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        // Verifica se todos os segmentos necessários estão `ready` na mesma sessão antes de criar o plano.
        for &seg_id in &params.segment_ids {
            let ok: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM segments WHERE segment_id = ?1 AND session_id = ?2 AND state = 'ready'",
                    params![seg_id, params.session_id],
                    |r| r.get(0),
                )
                .optional()?;
            if ok.is_none() {
                return Err(StoreError::Expired(format!(
                    "segmento {seg_id} já expirou ou não está pronto"
                )));
            }
        }

        tx.execute(
            "INSERT INTO exports (
                request_key, session_id, game_name, in_ms, out_ms, actual_in_ms, actual_out_ms,
                mode, local_path, state, plan_id, expires_utc_ms, created_utc_ms, updated_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'planning', ?10, ?11, ?12, ?12)",
            params![
                params.request_key,
                params.session_id,
                params.game_name,
                params.in_ms as i64,
                params.out_ms as i64,
                params.actual_in_ms.map(|v| v as i64),
                params.actual_out_ms.map(|v| v as i64),
                params.mode.as_str(),
                params.local_path,
                params.plan_id,
                params.expires_utc_ms,
                params.created_utc_ms,
            ],
        )?;
        let export_id = tx.last_insert_rowid();

        for &seg_id in &params.segment_ids {
            tx.execute(
                "INSERT INTO export_segments (export_id, segment_id) VALUES (?1, ?2)",
                params![export_id, seg_id],
            )?;
        }

        tx.commit()?;

        Ok(ExportRecord {
            export_id,
            request_key: params.request_key.clone(),
            session_id: Some(params.session_id),
            game_name: params.game_name.clone(),
            in_ms: params.in_ms,
            out_ms: params.out_ms,
            mode: params.mode.as_str().to_string(),
            local_path: params.local_path.clone(),
            state: ExportDbState::Planning,
            plan_id: Some(params.plan_id.clone()),
            expires_utc_ms: Some(params.expires_utc_ms),
            tail_snapshot_path: None,
        })
    }

    /// Converte um plano vivo `planning -> queued` mantendo os mesmos pins atomicamente (seção 8.1).
    pub fn confirm_export_plan(
        &mut self,
        plan_id: &str,
        request_key: &str,
        now_utc_ms: i64,
    ) -> Result<i64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT export_id, request_key, state FROM exports WHERE plan_id = ?1",
                params![plan_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let (export_id, stored_key, state) = found
            .ok_or_else(|| StoreError::Expired(format!("plano {plan_id} ausente ou expirado")))?;

        if stored_key != request_key {
            return Err(StoreError::InvalidState(
                "request_key não confere com o plano reservado".to_string(),
            ));
        }

        // Idempotência: repetição de confirmação já convertida retorna o mesmo export_id.
        if state == "queued" || state == "remuxing" || state == "local_ready" {
            tx.commit()?;
            return Ok(export_id);
        }
        if state != "planning" {
            return Err(StoreError::InvalidState(format!(
                "plano {plan_id} não pode ser confirmado a partir de {state}"
            )));
        }

        tx.execute(
            "UPDATE exports SET state = 'queued', updated_utc_ms = ?1 WHERE export_id = ?2 AND state = 'planning'",
            params![now_utc_ms, export_id],
        )?;
        tx.commit()?;
        Ok(export_id)
    }

    /// Cria um job `SaveLast` no estado `awaiting_tail` (Revisão 2.1), pinando os segmentos já prontos.
    /// Idempotente por `request_key`: repetição devolve o registro já existente sem erro de unicidade.
    pub fn create_save_last_export(
        &mut self,
        params: &CreateSaveLastParams,
    ) -> Result<ExportRecord, StoreError> {
        self.insert_save_last(params, ExportDbState::AwaitingTail)
    }

    /// Grava job e pins na mesma transação. Um histórico selado não aguarda cauda.
    pub(crate) fn queue_sealed_save_last(
        &mut self,
        params: &CreateSaveLastParams,
    ) -> Result<ExportRecord, StoreError> {
        if params.ready_segment_ids.is_empty() {
            return Err(StoreError::Expired("O trecho saiu do buffer durante o salvamento.".into()));
        }
        self.insert_save_last(params, ExportDbState::Queued)
    }

    fn insert_save_last(
        &mut self,
        params: &CreateSaveLastParams,
        state: ExportDbState,
    ) -> Result<ExportRecord, StoreError> {
        if params.out_ms <= params.in_ms {
            return Err(StoreError::InvalidState(
                "intervalo SaveLast inválido".to_string(),
            ));
        }

        if let Some(existing) = self.find_export_by_request_key(&params.request_key)? {
            return Ok(existing);
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO exports (
                request_key, session_id, game_name, in_ms, out_ms, mode, local_path,
                state, tail_snapshot_path, created_utc_ms, updated_utc_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?10, ?8, ?9, ?9)",
            params![
                params.request_key,
                params.session_id,
                params.game_name,
                params.in_ms as i64,
                params.out_ms as i64,
                params.mode.as_str(),
                params.local_path,
                params.tail_snapshot_path,
                params.created_utc_ms,
                state.as_str(),
            ],
        )?;
        let export_id = tx.last_insert_rowid();

        for &seg_id in &params.ready_segment_ids {
            tx.execute(
                "INSERT OR IGNORE INTO export_segments (export_id, segment_id) VALUES (?1, ?2)",
                params![export_id, seg_id],
            )?;
        }

        tx.commit()?;

        Ok(ExportRecord {
            export_id,
            request_key: params.request_key.clone(),
            session_id: Some(params.session_id),
            game_name: params.game_name.clone(),
            in_ms: params.in_ms,
            out_ms: params.out_ms,
            mode: params.mode.as_str().to_string(),
            local_path: params.local_path.clone(),
            state,
            plan_id: None,
            expires_utc_ms: None,
            tail_snapshot_path: params.tail_snapshot_path.clone(),
        })
    }

    /// Persiste `tail_snapshot_path` ainda no estado `awaiting_tail` (Revisão 2.1), garantindo que
    /// um crash antes da promoção para `queued` permita validação/promoção íntegra no recovery.
    pub fn set_export_tail_snapshot(
        &mut self,
        export_id: i64,
        tail_snapshot_path: &str,
        now_utc_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE exports
             SET tail_snapshot_path = ?1, updated_utc_ms = ?2
             WHERE export_id = ?3 AND state = 'awaiting_tail'",
            params![tail_snapshot_path, now_utc_ms, export_id],
        )?;
        if updated == 0 {
            return Err(StoreError::InvalidState(format!(
                "export {export_id} não está em awaiting_tail para anexar snapshot de cauda"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    /// Promove um `SaveLast` (`awaiting_tail -> queued`) quando a cauda foi capturada ou publicada.
    pub fn promote_awaiting_tail_to_queued(
        &mut self,
        export_id: i64,
        tail_snapshot_path: Option<&str>,
        extra_segment_ids: &[i64],
        now_utc_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE exports
             SET state = 'queued',
                 tail_snapshot_path = COALESCE(?1, tail_snapshot_path),
                 updated_utc_ms = ?2
             WHERE export_id = ?3 AND state = 'awaiting_tail'",
            params![tail_snapshot_path, now_utc_ms, export_id],
        )?;
        if updated == 0 {
            return Err(StoreError::InvalidState(format!(
                "export {export_id} não está em awaiting_tail"
            )));
        }

        for &seg_id in extra_segment_ids {
            tx.execute(
                "INSERT OR IGNORE INTO export_segments (export_id, segment_id) VALUES (?1, ?2)",
                params![export_id, seg_id],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Transita o estado de um job confirmado; recusa reabrir qualquer estado terminal.
    /// Em `local_ready`, `failed` ou `cancelled`, o trigger `release_terminal_pins` remove os pins.
    pub fn transition_export_state(
        &mut self,
        export_id: i64,
        new_state: ExportDbState,
        now_utc_ms: i64,
        error_code: Option<&str>,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_str: String = tx
            .query_row(
                "SELECT state FROM exports WHERE export_id = ?1",
                params![export_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("export {export_id}")))?;
        let current = ExportDbState::from_str(&current_str)?;
        if current.is_terminal() {
            return Err(StoreError::InvalidState(format!(
                "proibido reabrir job terminal ({current_str} -> {})",
                new_state.as_str()
            )));
        }

        tx.execute(
            "UPDATE exports SET state = ?1, error_code = COALESCE(?2, error_code), updated_utc_ms = ?3
             WHERE export_id = ?4",
            params![new_state.as_str(), error_code, now_utc_ms, export_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Finaliza um job em `local_ready`, gravando intervalo real ajustado ao IDR, tamanho total e
    /// checksum SHA-256 do artefato gerado. O trigger `release_terminal_pins` libera todos os pins.
    pub fn mark_export_local_ready(
        &mut self,
        export_id: i64,
        actual_in_ms: u64,
        actual_out_ms: u64,
        local_size_bytes: u64,
        local_checksum: &str,
        now_utc_ms: i64,
    ) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_str: String = tx
            .query_row(
                "SELECT state FROM exports WHERE export_id = ?1",
                params![export_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("export {export_id}")))?;
        let current = ExportDbState::from_str(&current_str)?;
        if current.is_terminal() {
            return Err(StoreError::InvalidState(format!(
                "proibido finalizar job já terminal ({current_str})"
            )));
        }

        tx.execute(
            "UPDATE exports
             SET state = 'local_ready',
                 actual_in_ms = ?1,
                 actual_out_ms = ?2,
                 local_size_bytes = ?3,
                 local_checksum = ?4,
                 updated_utc_ms = ?5
             WHERE export_id = ?6",
            params![
                actual_in_ms as i64,
                actual_out_ms as i64,
                local_size_bytes as i64,
                local_checksum,
                now_utc_ms,
                export_id,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Finaliza um job em `local_ready` e persiste `output_paths_json` atomicamente na mesma
    /// transação `BEGIN IMMEDIATE`, sem jamais engolir erro de persistência (Spec §6.4).
    pub fn mark_export_local_ready_with_paths(
        &mut self,
        export_id: i64,
        actual_in_ms: u64,
        actual_out_ms: u64,
        local_size_bytes: u64,
        local_checksum: &str,
        output_paths: &[String],
        now_utc_ms: i64,
    ) -> Result<(), StoreError> {
        if output_paths.is_empty() || output_paths.iter().any(|p| p.trim().is_empty()) {
            return Err(StoreError::InvalidState(
                "output_paths não pode ser vazio ao finalizar exportação".to_string(),
            ));
        }
        let json = serde_json::to_string(output_paths)
            .map_err(|e| StoreError::InvalidState(format!("serialização output_paths: {e}")))?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_str: String = tx
            .query_row(
                "SELECT state FROM exports WHERE export_id = ?1",
                params![export_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("export {export_id}")))?;
        let current = ExportDbState::from_str(&current_str)?;
        if current.is_terminal() {
            return Err(StoreError::InvalidState(format!(
                "proibido finalizar job já terminal ({current_str})"
            )));
        }

        let updated = tx.execute(
            "UPDATE exports
             SET state = 'local_ready',
                 actual_in_ms = ?1,
                 actual_out_ms = ?2,
                 local_size_bytes = ?3,
                 local_checksum = ?4,
                 output_paths_json = ?5,
                 updated_utc_ms = ?6
             WHERE export_id = ?7",
            params![
                actual_in_ms as i64,
                actual_out_ms as i64,
                local_size_bytes as i64,
                local_checksum,
                json,
                now_utc_ms,
                export_id,
            ],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(format!("export {export_id}")));
        }
        tx.commit()?;
        Ok(())
    }

    /// Registra os caminhos reais gravados em disco para a exportação (1 arquivo ou partes `_part01`/`_part02`).
    pub fn set_export_output_paths(
        &mut self,
        export_id: i64,
        paths: &[String],
    ) -> Result<(), StoreError> {
        let json = serde_json::to_string(paths)
            .map_err(|e| StoreError::InvalidState(format!("serialização output_paths: {e}")))?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE exports SET output_paths_json = ?1 WHERE export_id = ?2",
            params![json, export_id],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(format!("export {export_id}")));
        }
        tx.commit()?;
        Ok(())
    }

    /// Revisão 2.1: ao cancelar, desconectar ou expirar um plano `planning` nunca confirmado,
    /// executar `DELETE` (acionando `ON DELETE CASCADE` em `export_segments`) para não poluir
    /// o histórico nem colidir em `UNIQUE(local_path)`.
    pub fn delete_unconfirmed_plan(&mut self, export_id: i64) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            "DELETE FROM exports WHERE export_id = ?1 AND state = 'planning'",
            params![export_id],
        )?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    pub fn delete_unconfirmed_plans(&mut self, export_ids: &[i64]) -> Result<usize, StoreError> {
        if export_ids.is_empty() {
            return Ok(0);
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut total = 0usize;
        for &id in export_ids {
            total += tx.execute(
                "DELETE FROM exports WHERE export_id = ?1 AND state = 'planning'",
                params![id],
            )?;
        }
        tx.commit()?;
        Ok(total)
    }

    /// Usado exclusivamente na recuperação pós-crash (seção 7.2 / Revisão 2.1):
    /// remove planos `planning` vencidos por `expires_utc_ms <= now_utc_ms`.
    pub fn delete_expired_plans_by_utc_for_recovery(
        &mut self,
        now_utc_ms: i64,
    ) -> Result<Vec<i64>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut expired = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT export_id FROM exports WHERE state = 'planning' AND expires_utc_ms <= ?1",
            )?;
            let rows = stmt.query_map(params![now_utc_ms], |r| r.get::<_, i64>(0))?;
            for r in rows {
                expired.push(r?);
            }
        }
        for &id in &expired {
            tx.execute(
                "DELETE FROM exports WHERE export_id = ?1 AND state = 'planning'",
                params![id],
            )?;
        }
        tx.commit()?;
        Ok(expired)
    }

    pub fn get_export(&self, export_id: i64) -> Result<Option<ExportRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT export_id, request_key, session_id, game_name, in_ms, out_ms,
                        mode, local_path, state, plan_id, expires_utc_ms, tail_snapshot_path
                 FROM exports WHERE export_id = ?1",
                params![export_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, Option<i64>>(10)?,
                        r.get::<_, Option<String>>(11)?,
                    ))
                },
            )
            .optional()?;
        match row {
            Some(t) => Ok(Some(ExportRecord {
                export_id: t.0,
                request_key: t.1,
                session_id: t.2,
                game_name: t.3,
                in_ms: t.4 as u64,
                out_ms: t.5 as u64,
                mode: t.6,
                local_path: t.7,
                state: ExportDbState::from_str(&t.8)?,
                plan_id: t.9,
                expires_utc_ms: t.10,
                tail_snapshot_path: t.11,
            })),
            None => Ok(None),
        }
    }

    pub fn find_export_by_request_key(
        &self,
        request_key: &str,
    ) -> Result<Option<ExportRecord>, StoreError> {
        let id: Option<i64> = self
            .conn
            .query_row(
                "SELECT export_id FROM exports WHERE request_key = ?1",
                params![request_key],
                |r| r.get(0),
            )
            .optional()?;
        match id {
            Some(export_id) => self.get_export(export_id),
            None => Ok(None),
        }
    }

    pub fn get_export_outcome(
        &self,
        export_id: i64,
    ) -> Result<Option<ExportOutcomeRecord>, StoreError> {
        let Some(export) = self.get_export(export_id)? else {
            return Ok(None);
        };
        let extra: (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            i64,
            i64,
        ) = self.conn.query_row(
            "SELECT actual_in_ms, actual_out_ms, local_size_bytes, local_checksum, error_code,
                    output_paths_json, upload_state, created_utc_ms, updated_utc_ms
             FROM exports WHERE export_id = ?1",
            params![export_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )?;
        let output_paths: Vec<String> = extra
            .5
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                resolve_existing_export_paths_from_base(&export.local_path, export.state)
            });
        Ok(Some(ExportOutcomeRecord {
            export,
            actual_in_ms: extra.0.map(|v| v as u64),
            actual_out_ms: extra.1.map(|v| v as u64),
            local_size_bytes: extra.2.map(|v| v as u64),
            local_checksum: extra.3,
            error_code: extra.4,
            output_paths,
            upload_state: extra.6,
            created_utc_ms: extra.7,
            updated_utc_ms: extra.8,
        }))
    }

    pub fn get_export_pinned_segment_ids(&self, export_id: i64) -> Result<Vec<i64>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT es.segment_id
             FROM export_segments es
             JOIN segments s ON s.segment_id = es.segment_id
             WHERE es.export_id = ?1
             ORDER BY s.seq ASC",
        )?;
        let rows = stmt.query_map(params![export_id], |r| r.get::<_, i64>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_awaiting_tail_exports_for_session(
        &self,
        session_id: i64,
    ) -> Result<Vec<ExportRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT export_id FROM exports
             WHERE session_id = ?1 AND state = 'awaiting_tail'
             ORDER BY export_id ASC",
        )?;
        let ids: Vec<i64> = stmt
            .query_map(params![session_id], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(rec) = self.get_export(id)? {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Retorna todos os IDs de exportações/planos ativos que bloqueiam a troca a quente de
    /// `buffer_root` (`planning`, `awaiting_tail`, `queued`, `remuxing`), ordenados por `export_id`.
    pub fn list_active_export_ids(&self) -> Result<Vec<i64>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT export_id FROM exports
             WHERE state IN ('planning', 'awaiting_tail', 'queued', 'remuxing')
             ORDER BY export_id ASC",
        )?;
        let ids = stmt
            .query_map([], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    pub fn list_active_pins(&self) -> Result<Vec<(i64, i64)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT export_id, segment_id FROM export_segments ORDER BY export_id, segment_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Limite FIFO por tempo de mídia, excluindo pausas e períodos desligados.
    pub(crate) fn recorded_cutoff(&self, keep_ms: i64) -> Result<Option<i64>, StoreError> {
        Ok(self.conn.query_row(
            "SELECT MAX(end_utc_ms) FROM (
                SELECT end_utc_ms, SUM(SUM(end_ms-start_ms)) OVER (
                    ORDER BY end_utc_ms DESC ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
                ) AS newer_ms
                FROM segments WHERE state='ready' GROUP BY end_utc_ms
             ) WHERE newer_ms >= ?1",
            [keep_ms], |row| row.get(0),
        )?)
    }

    /// Seleciona e marca `'deleting'` o segmento `ready` mais antigo sem pin, dentro de `BEGIN IMMEDIATE` (seção 7.3).
    /// Antes de selecionar, remove via `DELETE` quaisquer `expired_plan_ids` (vencidos no relógio monotônico).
    pub fn select_and_mark_deleting_oldest(
        &mut self,
        expired_plan_ids: &[i64],
        cutoff_utc_ms: Option<i64>,
    ) -> Result<Option<DeletingSegment>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        for &plan_export_id in expired_plan_ids {
            tx.execute(
                "DELETE FROM exports WHERE export_id = ?1 AND state = 'planning'",
                params![plan_export_id],
            )?;
        }

        let candidate: Option<(i64, i64, String, String, i64)> = if let Some(cutoff) = cutoff_utc_ms
        {
            tx.query_row(
                "SELECT s.segment_id, s.session_id, sess.root_path, s.rel_path, s.size_bytes
                 FROM segments s
                 JOIN sessions sess ON sess.session_id = s.session_id
                 WHERE s.state = 'ready'
                   AND s.end_utc_ms <= ?1
                   AND NOT EXISTS (
                     SELECT 1 FROM export_segments es WHERE es.segment_id = s.segment_id
                   )
                 ORDER BY s.end_utc_ms ASC, s.segment_id ASC
                 LIMIT 1",
                params![cutoff],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
        } else {
            tx.query_row(
                "SELECT s.segment_id, s.session_id, sess.root_path, s.rel_path, s.size_bytes
                 FROM segments s
                 JOIN sessions sess ON sess.session_id = s.session_id
                 WHERE s.state = 'ready'
                   AND NOT EXISTS (
                     SELECT 1 FROM export_segments es WHERE es.segment_id = s.segment_id
                   )
                 ORDER BY s.end_utc_ms ASC, s.segment_id ASC
                 LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
        };

        let Some((segment_id, session_id, root_path, rel_path, size_bytes)) = candidate else {
            tx.commit()?;
            return Ok(None);
        };

        tx.execute(
            "UPDATE segments SET state = 'deleting' WHERE segment_id = ?1 AND state = 'ready'",
            params![segment_id],
        )?;

        let mut thumbnail_rel_paths = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT rel_path FROM thumbnails WHERE segment_id = ?1")?;
            let rows = stmt.query_map(params![segment_id], |r| r.get::<_, String>(0))?;
            for r in rows {
                thumbnail_rel_paths.push(r?);
            }
        }

        tx.commit()?;

        Ok(Some(DeletingSegment {
            segment_id,
            session_id,
            root_path,
            rel_path,
            size_bytes: size_bytes as u64,
            thumbnail_rel_paths,
        }))
    }

    /// Conclui a exclusão de um segmento após apagar os arquivos em disco.
    pub fn finalize_deleted_segment(&mut self, segment_id: i64) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM segments WHERE segment_id = ?1 AND state = 'deleting'",
            params![segment_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Remove sessões fechadas/interrompidas que não possuem mais mídia nem reservas ativas (seção 7.3).
    /// Nunca remove sessões em `recording` ou `paused`.
    pub fn cleanup_empty_closed_sessions(
        &mut self,
    ) -> Result<Vec<SessionCleanupTarget>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut targets = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT sess.session_id, sess.root_path, sess.init_path
                 FROM sessions sess
                 WHERE sess.state IN ('closed', 'interrupted')
                   AND NOT EXISTS (SELECT 1 FROM segments s WHERE s.session_id = sess.session_id)
                   AND NOT EXISTS (
                     SELECT 1 FROM exports e
                     WHERE e.session_id = sess.session_id
                       AND e.state IN ('planning','awaiting_tail','queued','remuxing')
                   )",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(SessionCleanupTarget {
                    session_id: r.get(0)?,
                    root_path: r.get(1)?,
                    init_path: r.get(2)?,
                })
            })?;
            for r in rows {
                targets.push(r?);
            }
        }

        for target in &targets {
            tx.execute(
                "DELETE FROM sessions WHERE session_id = ?1",
                params![target.session_id],
            )?;
        }
        tx.commit()?;
        Ok(targets)
    }

    /// Soma todos os bytes geridos no buffer (inits + segmentos inclusive `deleting` + miniaturas).
    pub fn total_managed_bytes(&self) -> Result<u64, StoreError> {
        let init_sum: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(init_bytes), 0) FROM sessions",
            [],
            |r| r.get(0),
        )?;
        let seg_sum: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM segments WHERE state IN ('writing','ready','deleting')",
            [],
            |r| r.get(0),
        )?;
        let thumb_sum: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM thumbnails",
            [],
            |r| r.get(0),
        )?;
        Ok((init_sum.max(0) as u64)
            .saturating_add(seg_sum.max(0) as u64)
            .saturating_add(thumb_sum.max(0) as u64))
    }

    pub fn count_terminal_pins(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM export_segments es
             JOIN exports e ON e.export_id = es.export_id
             WHERE e.state IN ('local_ready','failed','cancelled')",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn awaiting_tails(&self) -> Result<Vec<i64>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT export_id FROM exports WHERE state='awaiting_tail' ORDER BY export_id",
        )?;
        let ids = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    pub fn next_queued(&self) -> Result<Option<i64>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT export_id FROM exports WHERE state='queued' ORDER BY export_id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn remux_progress(&self, id: i64, bytes: u64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE exports SET local_size_bytes=?1 WHERE export_id=?2 AND state='remuxing'",
            params![bytes as i64, id],
        )?;
        Ok(())
    }

    pub fn count_exports(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM exports", [], |r| r.get(0))?)
    }

    /// Associa uma miniatura JPEG 320×180 gerada fora do caminho crítico a um segmento já `ready`.
    /// Se o segmento já estiver em `deleting` ou removido pela FIFO, retorna `Ok(None)`.
    pub fn attach_thumbnail_to_ready_segment(
        &mut self,
        segment_id: i64,
        thumb: &NewThumbnailParams,
    ) -> Result<Option<i64>, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_ready: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM segments WHERE segment_id = ?1 AND state = 'ready'",
                params![segment_id],
                |r| r.get(0),
            )
            .optional()?;
        if is_ready.is_none() {
            tx.commit()?;
            return Ok(None);
        }

        tx.execute(
            "INSERT OR IGNORE INTO thumbnails (segment_id, timestamp_ms, rel_path, size_bytes, width, height)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                segment_id,
                thumb.timestamp_ms as i64,
                thumb.rel_path,
                thumb.size_bytes as i64,
                i64::from(thumb.width),
                i64::from(thumb.height),
            ],
        )?;

        let thumb_id: Option<i64> = tx
            .query_row(
                "SELECT thumbnail_id FROM thumbnails WHERE segment_id = ?1 AND timestamp_ms = ?2",
                params![segment_id, thumb.timestamp_ms as i64],
                |r| r.get(0),
            )
            .optional()?;
        tx.commit()?;
        Ok(thumb_id)
    }

    /// Consulta paginada da linha do tempo por janela UTC (`[from_utc_ms, to_utc_ms)`) com
    /// metadados de jogo/sessão e cursor ordenado por `(start_utc_ms, segment_id)` (até 500 itens).
    pub fn query_timeline_page(
        &self,
        from_utc_ms: i64,
        to_utc_ms: i64,
        cursor: Option<TimelineCursor>,
        limit: usize,
    ) -> Result<TimelinePage, StoreError> {
        if to_utc_ms <= from_utc_ms {
            return Ok(TimelinePage {
                items: Vec::new(),
                next_cursor: None,
                has_more: false,
            });
        }
        let effective_limit = limit.clamp(1, 500);
        let fetch_limit = (effective_limit + 1) as i64;
        let mut items = Vec::with_capacity(effective_limit + 1);

        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(
            SegmentTuple,
            i64,
            String,
            String,
            i64,
            String,
            i64,
            i64,
        )> {
            Ok((
                (
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                    r.get(12)?,
                    r.get(13)?,
                    r.get(14)?,
                    r.get(15)?,
                ),
                r.get(16)?,
                r.get(17)?,
                r.get(18)?,
                r.get(19)?,
                r.get(20)?,
                r.get(21)?,
                r.get(22)?,
            ))
        };

        if let Some(c) = cursor {
            let mut stmt = self.conn.prepare(
                "SELECT s.segment_id, s.session_id, s.seq, s.run_no, s.break_reason, s.start_ms, s.end_ms,
                        s.start_utc_ms, s.end_utc_ms, s.rel_path, s.size_bytes, s.checksum, s.source_mask,
                        s.audio_trim_json, s.metadata_version, s.state,
                        g.game_id, g.exe_key, g.display_name, g.color_rgb,
                        sess.state, sess.width, sess.height
                 FROM segments s
                 JOIN sessions sess ON sess.session_id = s.session_id
                 JOIN games g ON g.game_id = sess.game_id
                 WHERE s.state = 'ready' AND s.end_ms > s.start_ms AND s.start_utc_ms < ?2 AND s.end_utc_ms > ?1
                   AND (s.start_utc_ms > ?3 OR (s.start_utc_ms = ?3 AND s.segment_id > ?4))
                 ORDER BY s.start_utc_ms ASC, s.segment_id ASC
                 LIMIT ?5",
            )?;
            let rows = stmt.query_map(
                params![
                    from_utc_ms,
                    to_utc_ms,
                    c.start_utc_ms,
                    c.segment_id,
                    fetch_limit
                ],
                map_row,
            )?;
            for row in rows {
                let (seg_t, game_id, exe_key, display_name, color_rgb, sess_state, width, height) =
                    row?;
                items.push(TimelineSegmentEntry {
                    segment: tuple_to_segment_record(seg_t)?,
                    game_id,
                    exe_key,
                    game_display_name: display_name,
                    game_color_rgb: color_rgb as u32,
                    session_state: SessionDbState::from_str(&sess_state)?,
                    width: width as u32,
                    height: height as u32,
                });
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT s.segment_id, s.session_id, s.seq, s.run_no, s.break_reason, s.start_ms, s.end_ms,
                        s.start_utc_ms, s.end_utc_ms, s.rel_path, s.size_bytes, s.checksum, s.source_mask,
                        s.audio_trim_json, s.metadata_version, s.state,
                        g.game_id, g.exe_key, g.display_name, g.color_rgb,
                        sess.state, sess.width, sess.height
                 FROM segments s
                 JOIN sessions sess ON sess.session_id = s.session_id
                 JOIN games g ON g.game_id = sess.game_id
                 WHERE s.state = 'ready' AND s.end_ms > s.start_ms AND s.start_utc_ms < ?2 AND s.end_utc_ms > ?1
                 ORDER BY s.start_utc_ms ASC, s.segment_id ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![from_utc_ms, to_utc_ms, fetch_limit], map_row)?;
            for row in rows {
                let (seg_t, game_id, exe_key, display_name, color_rgb, sess_state, width, height) =
                    row?;
                items.push(TimelineSegmentEntry {
                    segment: tuple_to_segment_record(seg_t)?,
                    game_id,
                    exe_key,
                    game_display_name: display_name,
                    game_color_rgb: color_rgb as u32,
                    session_state: SessionDbState::from_str(&sess_state)?,
                    width: width as u32,
                    height: height as u32,
                });
            }
        }

        let has_more = items.len() > effective_limit;
        if has_more {
            items.truncate(effective_limit);
        }
        let next_cursor = if has_more {
            items.last().map(|last| TimelineCursor {
                start_utc_ms: last.segment.start_utc_ms,
                segment_id: last.segment.segment_id,
            })
        } else {
            None
        };

        Ok(TimelinePage {
            items,
            next_cursor,
            has_more,
        })
    }

    /// Lista miniaturas de uma sessão dentro de `[from_ms, to_ms)` com paginação (até 128 por página).
    /// Exclui segmentos em `deleting` para nunca expor arquivos em remoção pela FIFO (seção 7.3).
    pub fn list_thumbnails_in_range(
        &self,
        session_id: i64,
        from_ms: u64,
        to_ms: u64,
        cursor: Option<ThumbnailCursor>,
        limit: usize,
    ) -> Result<(Vec<ThumbnailRecord>, Option<ThumbnailCursor>, bool), StoreError> {
        if to_ms <= from_ms {
            return Ok((Vec::new(), None, false));
        }
        let effective_limit = limit.clamp(1, 128);
        let fetch_limit = (effective_limit + 1) as i64;
        let mut items = Vec::with_capacity(effective_limit + 1);

        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<ThumbnailRecord> {
            Ok(ThumbnailRecord {
                thumbnail_id: r.get(0)?,
                segment_id: r.get(1)?,
                session_id: r.get(2)?,
                timestamp_ms: r.get::<_, i64>(3)? as u64,
                rel_path: r.get(4)?,
                size_bytes: r.get::<_, i64>(5)? as u64,
                width: r.get::<_, i64>(6)? as u32,
                height: r.get::<_, i64>(7)? as u32,
            })
        };

        if let Some(c) = cursor {
            let mut stmt = self.conn.prepare(
                "SELECT t.thumbnail_id, t.segment_id, s.session_id, t.timestamp_ms,
                        t.rel_path, t.size_bytes, t.width, t.height
                 FROM thumbnails t
                 JOIN segments s ON s.segment_id = t.segment_id
                 WHERE s.session_id = ?1 AND s.state = 'ready'
                   AND t.timestamp_ms >= ?2 AND t.timestamp_ms < ?3
                   AND (t.timestamp_ms > ?4 OR (t.timestamp_ms = ?4 AND t.thumbnail_id > ?5))
                 ORDER BY t.timestamp_ms ASC, t.thumbnail_id ASC
                 LIMIT ?6",
            )?;
            let rows = stmt.query_map(
                params![
                    session_id,
                    from_ms as i64,
                    to_ms as i64,
                    c.timestamp_ms as i64,
                    c.thumbnail_id,
                    fetch_limit
                ],
                map_row,
            )?;
            for r in rows {
                items.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT t.thumbnail_id, t.segment_id, s.session_id, t.timestamp_ms,
                        t.rel_path, t.size_bytes, t.width, t.height
                 FROM thumbnails t
                 JOIN segments s ON s.segment_id = t.segment_id
                 WHERE s.session_id = ?1 AND s.state = 'ready'
                   AND t.timestamp_ms >= ?2 AND t.timestamp_ms < ?3
                 ORDER BY t.timestamp_ms ASC, t.thumbnail_id ASC
                 LIMIT ?4",
            )?;
            let rows = stmt.query_map(
                params![session_id, from_ms as i64, to_ms as i64, fetch_limit],
                map_row,
            )?;
            for r in rows {
                items.push(r?);
            }
        }

        let has_more = items.len() > effective_limit;
        if has_more {
            items.truncate(effective_limit);
        }
        let next_cursor = if has_more {
            items.last().map(|last| ThumbnailCursor {
                timestamp_ms: last.timestamp_ms,
                thumbnail_id: last.thumbnail_id,
            })
        } else {
            None
        };

        Ok((items, next_cursor, has_more))
    }

    /// Resolve uma miniatura e a `root_path` da sessão somente quando o segmento pai está `ready`.
    /// Retorna `Ok(None)` (`Gone`) se o segmento estiver `deleting`, `lost` ou já removido pela FIFO.
    pub fn get_thumbnail_for_preview(
        &self,
        thumbnail_id: i64,
    ) -> Result<Option<(ThumbnailRecord, String)>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT t.thumbnail_id, t.segment_id, s.session_id, t.timestamp_ms,
                        t.rel_path, t.size_bytes, t.width, t.height, sess.root_path
                 FROM thumbnails t
                 JOIN segments s ON s.segment_id = t.segment_id
                 JOIN sessions sess ON sess.session_id = s.session_id
                 WHERE t.thumbnail_id = ?1 AND s.state = 'ready'",
                params![thumbnail_id],
                |r| {
                    Ok((
                        ThumbnailRecord {
                            thumbnail_id: r.get(0)?,
                            segment_id: r.get(1)?,
                            session_id: r.get(2)?,
                            timestamp_ms: r.get::<_, i64>(3)? as u64,
                            rel_path: r.get(4)?,
                            size_bytes: r.get::<_, i64>(5)? as u64,
                            width: r.get::<_, i64>(6)? as u32,
                            height: r.get::<_, i64>(7)? as u32,
                        },
                        r.get::<_, String>(8)?,
                    ))
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Lista jobs de exportação recentes (fila ativa + histórico) para exibição na UI.
    pub fn list_recent_exports(
        &self,
        limit: usize,
    ) -> Result<Vec<ExportOutcomeRecord>, StoreError> {
        let lim = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT export_id FROM exports ORDER BY created_utc_ms DESC, export_id DESC LIMIT ?1",
        )?;
        let ids: Vec<i64> = stmt
            .query_map(params![lim], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(outcome) = self.get_export_outcome(id)? {
                out.push(outcome);
            }
        }
        Ok(out)
    }

    /// Retorna o `export_id` mais antigo em estado `queued` aguardando remux.
    pub fn next_queued_export_id(&self) -> Result<Option<i64>, StoreError> {
        let id = self
            .conn
            .query_row(
                "SELECT export_id FROM exports WHERE state = 'queued' ORDER BY created_utc_ms ASC, export_id ASC LIMIT 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Lista todos os jogos conhecidos no índice SQLite com suas cores determinísticas.
    pub fn list_games(&self) -> Result<Vec<GameRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT game_id, exe_key, display_name, color_rgb FROM games ORDER BY display_name ASC, game_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(GameRecord {
                game_id: r.get(0)?,
                exe_key: r.get(1)?,
                display_name: r.get(2)?,
                color_rgb: r.get::<_, i64>(3)? as u32,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// O ID é o do SQLite, que pode divergir do contador em memória após um crash.
    pub fn save_last_target(&self) -> Result<Option<(i64, String, u64)>, StoreError> {
        Ok(self.conn.query_row(
            "SELECT s.session_id, g.display_name, s.end_ms
             FROM segments s JOIN sessions t ON s.session_id=t.session_id
             JOIN games g ON t.game_id=g.game_id
             WHERE s.state='ready' AND s.end_ms>s.start_ms
             ORDER BY (t.state='recording') DESC, s.end_utc_ms DESC, s.segment_id DESC LIMIT 1",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?)
    }

    /// Maior `session_id` já registrado no índice SQLite (0 se vazio).
    pub fn max_session_id(&self) -> Result<u64, StoreError> {
        let max_id: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(session_id), 0) FROM sessions",
            [],
            |r| r.get(0),
        )?;
        Ok(max_id.max(0) as u64)
    }

    /// Resumo leve dos segmentos `ready`: `(contagem, maior_segment_id, Option<(min_start_utc_ms, max_end_utc_ms)>)`.
    pub fn ready_segments_summary(&self) -> Result<(u64, i64, Option<(i64, i64)>), StoreError> {
        let (count, max_id, min_start, max_end): (i64, i64, Option<i64>, Option<i64>) =
            self.conn.query_row(
                "SELECT COUNT(*), COALESCE(MAX(segment_id), 0), MIN(start_utc_ms), MAX(end_utc_ms)
                 FROM segments WHERE state = 'ready'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
        Ok((count.max(0) as u64, max_id, min_start.zip(max_end)))
    }
}

pub(super) fn migrate(conn: &Connection) -> Result<(), StoreError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > 2 {
        return Err(StoreError::IntegrityFailure(format!(
            "Índice criado por versão mais recente (schema {version})"
        )));
    }
    if version == 0 {
        conn.execute_batch(MIGRATION_001_SQL)?;
    }
    if version < 2 {
        let tx = conn.unchecked_transaction()?;
        let has_name: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('games') WHERE lower(name)='display_name')",
            [], |row| row.get(0),
        )?;
        if !has_name {
            tx.execute_batch("ALTER TABLE games ADD COLUMN display_name TEXT NOT NULL DEFAULT '';
                              UPDATE games SET display_name = exe_key;")?;
        }
        ensure_exports_output_paths_column(&tx)?;
        tx.execute_batch("PRAGMA user_version = 2;")?;
        tx.commit()?;
    }
    Ok(())
}

fn ensure_exports_output_paths_column(conn: &Connection) -> Result<(), StoreError> {
    let mut has_col = false;
    {
        let mut stmt = conn.prepare("PRAGMA table_info(exports)")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        for col in rows {
            if col?.eq_ignore_ascii_case("output_paths_json") {
                has_col = true;
                break;
            }
        }
    }
    if !has_col {
        conn.execute_batch("ALTER TABLE exports ADD COLUMN output_paths_json TEXT;")?;
    }
    Ok(())
}

fn resolve_existing_export_paths_from_base(local_path: &str, state: ExportDbState) -> Vec<String> {
    if local_path.trim().is_empty() {
        return Vec::new();
    }
    let base = Path::new(local_path);
    if state == ExportDbState::LocalReady && !base.exists() {
        let mut parts = Vec::new();
        for idx in 1..=99 {
            let p = crate::media::derive_split_part_path(base, idx);
            if p.exists() {
                parts.push(p.to_string_lossy().to_string());
            } else {
                break;
            }
        }
        if !parts.is_empty() {
            return parts;
        }
    }
    vec![local_path.to_string()]
}

type SegmentTuple = (
    i64,
    i64,
    i64,
    i64,
    String,
    i64,
    i64,
    i64,
    i64,
    String,
    i64,
    Option<String>,
    i64,
    Option<String>,
    i32,
    String,
);

fn row_to_segment_tuple(r: &rusqlite::Row<'_>) -> rusqlite::Result<SegmentTuple> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
        r.get(11)?,
        r.get(12)?,
        r.get(13)?,
        r.get(14)?,
        r.get(15)?,
    ))
}

fn tuple_to_segment_record(t: SegmentTuple) -> Result<SegmentRecord, StoreError> {
    Ok(SegmentRecord {
        segment_id: t.0,
        session_id: t.1,
        seq: t.2 as u32,
        run_no: t.3 as u32,
        break_reason: t.4,
        start_ms: t.5 as u64,
        end_ms: t.6 as u64,
        start_utc_ms: t.7,
        end_utc_ms: t.8,
        rel_path: t.9,
        size_bytes: t.10 as u64,
        checksum: t.11,
        source_mask: t.12 as u8,
        audio_trim_json: t.13,
        metadata_version: t.14,
        state: SegmentDbState::from_str(&t.15)?,
    })
}

fn pick_deterministic_color(exe_key: &str, used: &HashSet<u32>) -> u32 {
    let mut hasher = Sha256::new();
    hasher.update(exe_key.as_bytes());
    let digest = hasher.finalize();
    let start_idx = (u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as usize)
        % GAME_COLOR_PALETTE.len();

    for offset in 0..GAME_COLOR_PALETTE.len() {
        let color = GAME_COLOR_PALETTE[(start_idx + offset) % GAME_COLOR_PALETTE.len()];
        if !used.contains(&color) {
            return color;
        }
    }

    // Fallback determinístico quando todas as 16 cores da paleta já foram usadas.
    ((u32::from(digest[0]) << 16) | (u32::from(digest[1]) << 8) | u32::from(digest[2]))
        & 0x00FF_FFFF
}
