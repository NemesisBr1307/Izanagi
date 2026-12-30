use crate::media::{
    bytes_to_hex, parse_and_verify_fragment_m4s, validate_init_segment, AudioTrimMap,
    FRAGMENT_METADATA_VERSION,
};
use crate::store::index::{StoreError, MIGRATION_001_SQL};
use crate::store::writer::{
    remove_dir_if_empty, remove_file_with_retry, ManagedBufferRoot, MAX_FRAGMENT_BYTES,
    OWNERSHIP_MARKER_FILENAME,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Opções para a rotina de recuperação pós-crash do armazenamento local (seção 7.2 / Revisão 2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryOptions {
    /// Relógio UTC atual em milissegundos, usado exclusivamente para expirar planos `planning` pós-crash
    /// e datar sessões marcadas como `interrupted`.
    pub now_utc_ms: i64,
    /// Tamanho máximo aceito por fragmento `.m4s` (padrão: 32 MiB).
    pub max_fragment_bytes: u64,
    /// Diretório opcional de exportação para limpar restos `.part`/`.tmp` de remux interrompido.
    pub export_root: Option<PathBuf>,
}

impl RecoveryOptions {
    pub fn new(now_utc_ms: i64) -> Self {
        Self {
            now_utc_ms,
            max_fragment_bytes: MAX_FRAGMENT_BYTES,
            export_root: None,
        }
    }

    pub fn with_export_root(mut self, export_root: PathBuf) -> Self {
        self.export_root = Some(export_root);
        self
    }

    pub fn with_max_fragment_bytes(mut self, max_fragment_bytes: u64) -> Self {
        self.max_fragment_bytes = max_fragment_bytes.max(1024);
        self
    }
}

/// Relatório detalhado da reconciliação pós-crash entre disco e índice SQLite.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub sqlite_quick_check_ok: bool,
    pub interrupted_sessions: usize,
    pub expired_plans_deleted: usize,
    pub invalid_plans_deleted: usize,
    pub segments_deleting_finalized: usize,
    pub segments_writing_recovered_ready: usize,
    pub segments_writing_discarded: usize,
    pub segments_ready_verified: usize,
    pub segments_ready_corrupted_or_missing: usize,
    pub orphan_thumbnails_removed: usize,
    pub awaiting_tail_promoted_to_queued: usize,
    pub awaiting_tail_failed: usize,
    pub remuxing_requeued: usize,
    pub remuxing_failed: usize,
    pub queued_failed_missing_media: usize,
    pub orphan_pins_removed: usize,
    pub orphan_files_removed: usize,
    pub empty_sessions_cleaned: usize,
}

#[derive(Debug, Clone)]
struct SessionInfo {
    session_id: i64,
    config_hash: String,
    init_valid: bool,
}

#[derive(Debug, Clone)]
struct SegmentRow {
    segment_id: i64,
    session_id: i64,
    seq: u32,
    run_no: u32,
    start_ms: u64,
    end_ms: u64,
    start_utc_ms: i64,
    end_utc_ms: i64,
    rel_path: String,
    size_bytes: u64,
    checksum: Option<String>,
    source_mask: u8,
    audio_trim_json: Option<String>,
    metadata_version: i32,
}

#[derive(Debug, Clone)]
struct ExportRow {
    export_id: i64,
    session_id: Option<i64>,
    local_path: String,
    state: String,
    tail_snapshot_path: Option<String>,
}

/// Executa a reconciliação completa pós-crash entre a raiz gerenciada do buffer e o índice SQLite.
///
/// Ordem determinística e segura:
/// 1. Valida disponibilidade do volume (`ManagedBufferRoot::ensure_online`) e `PRAGMA quick_check`.
/// 2. Marca sessões `recording`/`paused` interrompidas como `interrupted`.
/// 3. Executa `DELETE` nos planos `planning` vencidos (`expires_utc_ms <= now_utc_ms`), acionando
///    `ON DELETE CASCADE` em `export_segments` e liberando `UNIQUE(local_path)`.
/// 4. Finaliza segmentos `deleting` pendentes.
/// 5. Reconcilia segmentos `writing` (promovendo a `ready` somente se o `.m4s` final existir e passar
///    integralmente na validação BMFF + caixa `uuid` + SHA-256 + `config_hash`, ou descartando).
/// 6. Revalida todos os segmentos `ready` no disco via `parse_and_verify_fragment_m4s`, comparando
///    `IZANAGI_FRAGMENT_UUID`, SHA-256 e todos os metadados com o SQLite; segmentos corrompidos,
///    truncados ou divergentes têm o arquivo removido e são marcados `lost`.
/// 7. Reconcilia jobs `awaiting_tail` (`SaveLast`), `remuxing`, `queued` e `planning` restantes,
///    sem jamais exportar clipe truncado silenciosamente quando a cauda estiver ausente/corrompida.
/// 8. Remove pins órfãos defensivamente, remove arquivos órfãos/parciais gerenciados (`.m4s`, `.part`,
///    `.tmp`, `.jpg` órfãos) preservando o marcador e arquivos de terceiros, e limpa sessões vazias.
pub fn recover_store(
    db_path: &Path,
    managed_root: &ManagedBufferRoot,
    options: &RecoveryOptions,
) -> Result<RecoveryReport, StoreError> {
    managed_root.ensure_online()?;

    let mut conn = open_recovery_connection(db_path)?;
    let mut report = RecoveryReport::default();

    // 1) Verificação estrutural do índice SQLite.
    let qc: String = conn.query_row("PRAGMA quick_check;", [], |r| r.get(0))?;
    if !qc.eq_ignore_ascii_case("ok") {
        return Err(StoreError::IntegrityFailure(format!(
            "PRAGMA quick_check falhou na recuperação: {qc}"
        )));
    }
    report.sqlite_quick_check_ok = true;

    // 2) Marca sessões que estavam ativas antes da queda como `interrupted`.
    {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE sessions
             SET state = 'interrupted',
                 ended_utc_ms = COALESCE(ended_utc_ms, ?1),
                 end_reason = COALESCE(end_reason, 'crash_recovery')
             WHERE state IN ('recording', 'paused')",
            params![options.now_utc_ms],
        )?;
        tx.commit()?;
        report.interrupted_sessions = changed;
    }

    // 3) Planos `planning` vencidos pós-crash: `DELETE` exclusivo por `expires_utc_ms <= now_utc_ms`
    //    (Revisão 2.1: libera pins via ON DELETE CASCADE e evita colisão em UNIQUE(local_path)).
    {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            "DELETE FROM exports WHERE state = 'planning' AND expires_utc_ms <= ?1",
            params![options.now_utc_ms],
        )?;
        tx.commit()?;
        report.expired_plans_deleted = deleted;
    }

    // Carrega sessões e valida `init.mp4` de cada uma.
    let sessions = load_sessions_and_validate_inits(&conn, managed_root)?;

    // 4) Finaliza segmentos que ficaram em `state = 'deleting'`.
    report.segments_deleting_finalized = finalize_deleting_segments(&mut conn, managed_root)?;

    // 5) Revalida todos os segmentos em `state = 'ready'` lendo caixa `uuid` + SHA-256 + SQLite
    //    antes de reconciliar `writing`, evitando falsos conflitos de sobreposição com linhas corrompidas.
    let (ready_ok, ready_bad, missing_thumbs) =
        verify_ready_segments(&mut conn, managed_root, &sessions, options.max_fragment_bytes)?;
    report.segments_ready_verified = ready_ok;
    report.segments_ready_corrupted_or_missing = ready_bad;
    report.orphan_thumbnails_removed = missing_thumbs;

    // 6) Reconcilia segmentos em `state = 'writing'`.
    let (writing_recovered, writing_discarded) =
        reconcile_writing_segments(&mut conn, managed_root, &sessions, options.max_fragment_bytes)?;
    report.segments_writing_recovered_ready = writing_recovered;
    report.segments_writing_discarded = writing_discarded;

    // 7) Reconcilia jobs `awaiting_tail`, `remuxing`, `queued` e `planning` remanescentes.
    reconcile_exports(&mut conn, managed_root, &sessions, options, &mut report)?;

    // 8) Varredura defensiva de pins órfãos (zero pins em estados terminais ou segmentos não-ready).
    report.orphan_pins_removed = purge_orphan_pins(&mut conn)?;

    // 9) Limpa arquivos órfãos e temporários gerenciados no disco (`IzanagiBuffer/<uuid>/` e `export_root`).
    report.orphan_files_removed = cleanup_orphan_managed_files(&conn, managed_root, options)?;

    // 10) Limpa sessões fechadas/interrompidas que ficaram vazias e sem exports ativos.
    report.empty_sessions_cleaned = cleanup_empty_sessions(&mut conn, managed_root)?;

    // Checkpoint PASSIVE ao final da recuperação.
    conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;

    Ok(report)
}

fn open_recovery_connection(db_path: &Path) -> Result<Connection, StoreError> {
    if !db_path.exists() {
        return Err(StoreError::NotFound(format!(
            "índice SQLite ausente em {}",
            db_path.display()
        )));
    }
    let conn = Connection::open(db_path)?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;",
    )?;
    let user_version: i64 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    if user_version == 0 {
        conn.execute_batch(MIGRATION_001_SQL)?;
    } else if user_version != 1 {
        return Err(StoreError::IntegrityFailure(format!(
            "user_version SQLite incompatível na recuperação: {user_version}"
        )));
    }
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = NORMAL;",
    )?;
    Ok(conn)
}

fn load_sessions_and_validate_inits(
    conn: &Connection,
    managed_root: &ManagedBufferRoot,
) -> Result<HashMap<i64, SessionInfo>, StoreError> {
    let mut stmt =
        conn.prepare("SELECT session_id, init_path, config_hash FROM sessions ORDER BY session_id")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;

    let mut out = HashMap::new();
    for r in rows {
        let (session_id, init_path, config_hash) = r?;
        let init_valid = match managed_root.resolve_safe_rel_path(&init_path) {
            Ok(abs) if abs.is_file() => fs::read(&abs)
                .ok()
                .and_then(|bytes| validate_init_segment(&bytes).ok())
                .is_some(),
            _ => false,
        };
        out.insert(
            session_id,
            SessionInfo {
                session_id,
                config_hash,
                init_valid,
            },
        );
    }
    Ok(out)
}

fn finalize_deleting_segments(
    conn: &mut Connection,
    managed_root: &ManagedBufferRoot,
) -> Result<usize, StoreError> {
    let deleting = load_segments_by_state(conn, "deleting")?;
    let mut count = 0usize;

    for seg in deleting {
        if let Ok(abs) = managed_root.resolve_safe_rel_path(&seg.rel_path) {
            let _ = remove_file_with_retry(&abs);
        }
        let part_rel = format!("{}.part", seg.rel_path);
        if let Ok(part_abs) = managed_root.resolve_safe_rel_path(&part_rel) {
            let _ = remove_file_with_retry(&part_abs);
        }

        let thumb_paths = load_thumbnail_paths_for_segment(conn, seg.segment_id)?;
        for t_rel in thumb_paths {
            if let Ok(t_abs) = managed_root.resolve_safe_rel_path(&t_rel) {
                let _ = remove_file_with_retry(&t_abs);
            }
        }

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM export_segments WHERE segment_id = ?1",
            params![seg.segment_id],
        )?;
        tx.execute(
            "DELETE FROM segments WHERE segment_id = ?1 AND state = 'deleting'",
            params![seg.segment_id],
        )?;
        tx.commit()?;
        count += 1;
    }

    Ok(count)
}

fn reconcile_writing_segments(
    conn: &mut Connection,
    managed_root: &ManagedBufferRoot,
    sessions: &HashMap<i64, SessionInfo>,
    max_fragment_bytes: u64,
) -> Result<(usize, usize), StoreError> {
    let writing = load_segments_by_state(conn, "writing")?;
    let mut recovered = 0usize;
    let mut discarded = 0usize;

    for seg in writing {
        // Sempre remove qualquer `.m4s.part` inacabado da escrita interrompida.
        let part_rel = format!("{}.part", seg.rel_path);
        if let Ok(part_abs) = managed_root.resolve_safe_rel_path(&part_rel) {
            let _ = remove_file_with_retry(&part_abs);
        }

        let Some(sess) = sessions.get(&seg.session_id) else {
            discard_writing_segment(conn, managed_root, &seg)?;
            discarded += 1;
            continue;
        };

        let abs_path = match managed_root.resolve_safe_rel_path(&seg.rel_path) {
            Ok(p) if p.is_file() => p,
            _ => {
                discard_writing_segment(conn, managed_root, &seg)?;
                discarded += 1;
                continue;
            }
        };

        // O `.m4s` final já foi renomeado antes do crash; valida integralmente via BMFF + UUID + SHA-256.
        let verified = match read_and_verify_file(&abs_path, max_fragment_bytes) {
            Ok(v) => v,
            Err(_) => {
                discard_writing_segment(conn, managed_root, &seg)?;
                discarded += 1;
                continue;
            }
        };

        let config_hash_matches =
            bytes_to_hex(&verified.metadata.config_hash_sha256) == sess.config_hash;
        let basic_identity_matches = verified.metadata.version == FRAGMENT_METADATA_VERSION
            && verified.metadata.session_id == seg.session_id as u64
            && verified.metadata.seq == seg.seq
            && config_hash_matches;

        // Se já havia passado pela preparação (metadata_version == 1), exige coincidência exata com o SQLite.
        let prepared_matches = if seg.metadata_version == 1 {
            seg.size_bytes == verified.size_bytes
                && seg.checksum.as_deref() == Some(verified.file_sha256_hex.as_str())
                && seg.start_ms == verified.metadata.start_ms
                && seg.end_ms == verified.metadata.end_ms
                && seg.start_utc_ms == verified.metadata.start_utc_ms
                && seg.end_utc_ms == verified.metadata.end_utc_ms
                && seg.source_mask == verified.metadata.source_mask
        } else {
            true
        };

        if !basic_identity_matches || !prepared_matches {
            discard_writing_segment(conn, managed_root, &seg)?;
            discarded += 1;
            continue;
        }

        let trim_json = match verified.metadata.audio_trims.to_json() {
            Ok(j) => j,
            Err(_) => {
                discard_writing_segment(conn, managed_root, &seg)?;
                discarded += 1;
                continue;
            }
        };

        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let overlap_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM segments
             WHERE session_id = ?1 AND segment_id <> ?2 AND state = 'ready'
               AND start_ms < ?4 AND end_ms > ?3",
            params![
                seg.session_id,
                seg.segment_id,
                verified.metadata.start_ms as i64,
                verified.metadata.end_ms as i64
            ],
            |r| r.get(0),
        )?;
        if overlap_count > 0 {
            tx.rollback()?;
            discard_writing_segment(conn, managed_root, &seg)?;
            discarded += 1;
            continue;
        }

        tx.execute(
            "UPDATE segments
             SET run_no = ?1,
                 break_reason = ?2,
                 start_ms = ?3,
                 end_ms = ?4,
                 start_utc_ms = ?5,
                 end_utc_ms = ?6,
                 size_bytes = ?7,
                 checksum = ?8,
                 source_mask = ?9,
                 audio_trim_json = ?10,
                 metadata_version = 1,
                 state = 'ready'
             WHERE segment_id = ?11 AND state = 'writing'",
            params![
                i64::from(verified.metadata.run_no),
                verified.metadata.break_reason.as_sql_str(),
                verified.metadata.start_ms as i64,
                verified.metadata.end_ms as i64,
                verified.metadata.start_utc_ms,
                verified.metadata.end_utc_ms,
                verified.size_bytes as i64,
                verified.file_sha256_hex,
                i64::from(verified.metadata.source_mask),
                trim_json,
                seg.segment_id,
            ],
        )?;
        tx.commit()?;
        recovered += 1;
    }

    Ok((recovered, discarded))
}

fn discard_writing_segment(
    conn: &mut Connection,
    managed_root: &ManagedBufferRoot,
    seg: &SegmentRow,
) -> Result<(), StoreError> {
    if let Ok(abs) = managed_root.resolve_safe_rel_path(&seg.rel_path) {
        let _ = remove_file_with_retry(&abs);
    }
    let part_rel = format!("{}.part", seg.rel_path);
    if let Ok(part_abs) = managed_root.resolve_safe_rel_path(&part_rel) {
        let _ = remove_file_with_retry(&part_abs);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM export_segments WHERE segment_id = ?1",
        params![seg.segment_id],
    )?;
    tx.execute(
        "DELETE FROM segments WHERE segment_id = ?1 AND state = 'writing'",
        params![seg.segment_id],
    )?;
    tx.commit()?;
    Ok(())
}

fn verify_ready_segments(
    conn: &mut Connection,
    managed_root: &ManagedBufferRoot,
    sessions: &HashMap<i64, SessionInfo>,
    max_fragment_bytes: u64,
) -> Result<(usize, usize, usize), StoreError> {
    let ready = load_segments_by_state(conn, "ready")?;
    let mut verified_ok = 0usize;
    let mut corrupted = 0usize;
    let mut orphan_thumbs = 0usize;

    for seg in ready {
        let valid = is_ready_segment_intact(&seg, managed_root, sessions, max_fragment_bytes);
        if valid {
            verified_ok += 1;
            // Limpa eventuais linhas de miniaturas cujo `.jpg` sumiu do disco.
            let thumbs = load_thumbnail_rows_for_segment(conn, seg.segment_id)?;
            for (thumb_id, t_rel) in thumbs {
                let exists = managed_root
                    .resolve_safe_rel_path(&t_rel)
                    .map(|p| p.is_file())
                    .unwrap_or(false);
                if !exists {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    tx.execute(
                        "DELETE FROM thumbnails WHERE thumbnail_id = ?1",
                        params![thumb_id],
                    )?;
                    tx.commit()?;
                    orphan_thumbs += 1;
                }
            }
        } else {
            // Descarta o arquivo corrompido/divergente e marca o segmento como `lost`.
            if let Ok(abs) = managed_root.resolve_safe_rel_path(&seg.rel_path) {
                let _ = remove_file_with_retry(&abs);
            }
            let thumb_paths = load_thumbnail_paths_for_segment(conn, seg.segment_id)?;
            for t_rel in thumb_paths {
                if let Ok(t_abs) = managed_root.resolve_safe_rel_path(&t_rel) {
                    let _ = remove_file_with_retry(&t_abs);
                }
            }

            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM thumbnails WHERE segment_id = ?1",
                params![seg.segment_id],
            )?;
            tx.execute(
                "UPDATE segments SET state = 'lost' WHERE segment_id = ?1 AND state = 'ready'",
                params![seg.segment_id],
            )?;
            tx.commit()?;
            corrupted += 1;
        }
    }

    Ok((verified_ok, corrupted, orphan_thumbs))
}

fn is_ready_segment_intact(
    seg: &SegmentRow,
    managed_root: &ManagedBufferRoot,
    sessions: &HashMap<i64, SessionInfo>,
    max_fragment_bytes: u64,
) -> bool {
    let Some(sess) = sessions.get(&seg.session_id) else {
        return false;
    };
    let Ok(abs) = managed_root.resolve_safe_rel_path(&seg.rel_path) else {
        return false;
    };
    if !abs.is_file() {
        return false;
    }
    let Ok(verified) = read_and_verify_file(&abs, max_fragment_bytes) else {
        return false;
    };

    let Some(expected_checksum) = seg.checksum.as_deref() else {
        return false;
    };
    let Some(trim_json) = seg.audio_trim_json.as_deref() else {
        return false;
    };
    let Ok(db_trims) = AudioTrimMap::from_json(trim_json) else {
        return false;
    };

    verified.metadata.version == FRAGMENT_METADATA_VERSION
        && seg.metadata_version == 1
        && verified.size_bytes == seg.size_bytes
        && verified.file_sha256_hex == expected_checksum
        && verified.metadata.session_id == seg.session_id as u64
        && verified.metadata.seq == seg.seq
        && verified.metadata.run_no == seg.run_no
        && verified.metadata.start_ms == seg.start_ms
        && verified.metadata.end_ms == seg.end_ms
        && verified.metadata.start_utc_ms == seg.start_utc_ms
        && verified.metadata.end_utc_ms == seg.end_utc_ms
        && verified.metadata.source_mask == seg.source_mask
        && verified.metadata.audio_trims == db_trims
        && bytes_to_hex(&verified.metadata.config_hash_sha256) == sess.config_hash
}

fn reconcile_exports(
    conn: &mut Connection,
    managed_root: &ManagedBufferRoot,
    sessions: &HashMap<i64, SessionInfo>,
    options: &RecoveryOptions,
    report: &mut RecoveryReport,
) -> Result<(), StoreError> {
    let active_exports = load_active_exports(conn)?;

    for exp in active_exports {
        let session_info = exp.session_id.and_then(|sid| sessions.get(&sid));
        let init_ok = session_info.map(|s| s.init_valid).unwrap_or(false);
        let (pin_count, all_pins_ready) = inspect_export_pins(conn, exp.export_id)?;

        match exp.state.as_str() {
            "planning" => {
                // Planos não vencidos ainda podem perder segmentos após queda; remove via DELETE.
                if !init_ok || pin_count == 0 || !all_pins_ready {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let deleted = tx.execute(
                        "DELETE FROM exports WHERE export_id = ?1 AND state = 'planning'",
                        params![exp.export_id],
                    )?;
                    tx.commit()?;
                    report.invalid_plans_deleted += deleted;
                }
            }
            "awaiting_tail" => {
                // Revisão 2.1: SaveLast interrompido só avança para `queued` se a cauda existir e
                // passar integralmente na validação BMFF + UUID + SHA-256; jamais exporta truncado.
                let tail_validation = validate_tail_snapshot(
                    managed_root,
                    exp.tail_snapshot_path.as_deref(),
                    session_info,
                    options.max_fragment_bytes,
                );
                match tail_validation {
                    Ok(()) if init_ok && all_pins_ready => {
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        tx.execute(
                            "UPDATE exports SET state = 'queued', updated_utc_ms = ?1
                             WHERE export_id = ?2 AND state = 'awaiting_tail'",
                            params![options.now_utc_ms, exp.export_id],
                        )?;
                        tx.commit()?;
                        report.awaiting_tail_promoted_to_queued += 1;
                    }
                    Ok(()) => {
                        fail_export_and_release_pins(
                            conn,
                            exp.export_id,
                            "pinned_segment_lost",
                            options.now_utc_ms,
                        )?;
                        report.awaiting_tail_failed += 1;
                    }
                    Err(err_code) => {
                        if let Some(rel) = exp.tail_snapshot_path.as_deref() {
                            if let Ok(abs) = managed_root.resolve_safe_rel_path(rel) {
                                let _ = remove_file_with_retry(&abs);
                            }
                        }
                        fail_export_and_release_pins(
                            conn,
                            exp.export_id,
                            err_code,
                            options.now_utc_ms,
                        )?;
                        report.awaiting_tail_failed += 1;
                    }
                }
            }
            "remuxing" => {
                // Remove parciais do destino antes de retomar ou falhar explicitamente.
                cleanup_partial_export_outputs(&exp.local_path);

                let tail_ok = match exp.tail_snapshot_path.as_deref() {
                    Some(tail_rel) => validate_tail_snapshot(
                        managed_root,
                        Some(tail_rel),
                        session_info,
                        options.max_fragment_bytes,
                    )
                    .is_ok(),
                    None => true,
                };

                if init_ok && pin_count > 0 && all_pins_ready && tail_ok {
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    tx.execute(
                        "UPDATE exports SET state = 'queued', updated_utc_ms = ?1
                         WHERE export_id = ?2 AND state = 'remuxing'",
                        params![options.now_utc_ms, exp.export_id],
                    )?;
                    tx.commit()?;
                    report.remuxing_requeued += 1;
                } else {
                    fail_export_and_release_pins(
                        conn,
                        exp.export_id,
                        "interrupted_remux_missing_media",
                        options.now_utc_ms,
                    )?;
                    report.remuxing_failed += 1;
                }
            }
            "queued" => {
                let tail_ok = match exp.tail_snapshot_path.as_deref() {
                    Some(tail_rel) => validate_tail_snapshot(
                        managed_root,
                        Some(tail_rel),
                        session_info,
                        options.max_fragment_bytes,
                    )
                    .is_ok(),
                    None => true,
                };
                if !init_ok || (pin_count == 0 && exp.tail_snapshot_path.is_none()) || !all_pins_ready || !tail_ok
                {
                    fail_export_and_release_pins(
                        conn,
                        exp.export_id,
                        "pinned_segment_lost",
                        options.now_utc_ms,
                    )?;
                    report.queued_failed_missing_media += 1;
                }
            }
            _ => {}
        }
    }

    Ok(())
}

fn validate_tail_snapshot(
    managed_root: &ManagedBufferRoot,
    tail_snapshot_path: Option<&str>,
    session_info: Option<&SessionInfo>,
    max_fragment_bytes: u64,
) -> Result<(), &'static str> {
    let Some(rel) = tail_snapshot_path else {
        return Err("tail_snapshot_missing");
    };
    let Some(sess) = session_info else {
        return Err("tail_session_missing");
    };
    let abs = managed_root
        .resolve_safe_rel_path(rel)
        .map_err(|_| "tail_snapshot_unsafe_path")?;
    if !abs.is_file() {
        return Err("tail_snapshot_missing");
    }
    let verified =
        read_and_verify_file(&abs, max_fragment_bytes).map_err(|_| "tail_snapshot_corrupt")?;
    if verified.metadata.version != FRAGMENT_METADATA_VERSION
        || verified.metadata.session_id != sess.session_id as u64
        || bytes_to_hex(&verified.metadata.config_hash_sha256) != sess.config_hash
    {
        return Err("tail_snapshot_corrupt");
    }
    Ok(())
}

fn fail_export_and_release_pins(
    conn: &mut Connection,
    export_id: i64,
    error_code: &str,
    now_utc_ms: i64,
) -> Result<(), StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Trigger `release_terminal_pins` remove automaticamente `export_segments` ao entrar em `failed`.
    tx.execute(
        "UPDATE exports
         SET state = 'failed',
             error_code = ?1,
             updated_utc_ms = ?2
         WHERE export_id = ?3
           AND state NOT IN ('local_ready', 'failed', 'cancelled')",
        params![error_code, now_utc_ms, export_id],
    )?;
    tx.commit()?;
    Ok(())
}

fn purge_orphan_pins(conn: &mut Connection) -> Result<usize, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let removed = tx.execute(
        "DELETE FROM export_segments
         WHERE export_id IN (
             SELECT export_id FROM exports
             WHERE state IN ('local_ready', 'failed', 'cancelled')
         )
         OR segment_id IN (
             SELECT segment_id FROM segments
             WHERE state <> 'ready'
         )",
        [],
    )?;
    tx.commit()?;
    Ok(removed)
}

fn cleanup_orphan_managed_files(
    conn: &Connection,
    managed_root: &ManagedBufferRoot,
    options: &RecoveryOptions,
) -> Result<usize, StoreError> {
    // Monta conjunto de caminhos relativos ativos no índice SQLite.
    let mut known_paths = HashSet::<PathBuf>::new();

    {
        let mut stmt = conn.prepare("SELECT init_path FROM sessions")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            if let Ok(abs) = managed_root.resolve_safe_rel_path(&r?) {
                known_paths.insert(abs);
            }
        }
    }
    {
        let mut stmt =
            conn.prepare("SELECT rel_path FROM segments WHERE state IN ('ready', 'writing')")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            if let Ok(abs) = managed_root.resolve_safe_rel_path(&r?) {
                known_paths.insert(abs);
            }
        }
    }
    {
        let mut stmt = conn.prepare("SELECT rel_path FROM thumbnails")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            if let Ok(abs) = managed_root.resolve_safe_rel_path(&r?) {
                known_paths.insert(abs);
            }
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT tail_snapshot_path FROM exports
             WHERE tail_snapshot_path IS NOT NULL
               AND state IN ('planning', 'awaiting_tail', 'queued', 'remuxing')",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            if let Ok(abs) = managed_root.resolve_safe_rel_path(&r?) {
                known_paths.insert(abs);
            }
        }
    }

    let mut removed = 0usize;
    let marker_abs = managed_root.dir().join(OWNERSHIP_MARKER_FILENAME);
    walk_and_clean_orphans(
        managed_root.dir(),
        &marker_abs,
        &known_paths,
        &mut removed,
    )?;

    if let Some(export_root) = options.export_root.as_deref() {
        if export_root.is_dir() {
            if let Ok(entries) = fs::read_dir(export_root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                        let lower = name.to_ascii_lowercase();
                        if lower.ends_with(".mp4.part") || lower.ends_with(".mp4.tmp") {
                            if let Ok(true) = remove_file_with_retry(&path) {
                                removed += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(removed)
}

fn walk_and_clean_orphans(
    dir: &Path,
    marker_abs: &Path,
    known_paths: &HashSet<PathBuf>,
    removed: &mut usize,
) -> Result<(), StoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(StoreError::Io(err.to_string())),
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_reparse_or_symlink(&meta) {
            continue;
        }
        if meta.is_dir() {
            walk_and_clean_orphans(&path, marker_abs, known_paths, removed)?;
            continue;
        }
        if path == marker_abs {
            continue;
        }

        let is_managed_artifact = is_izanagi_managed_filename(&path);
        if is_managed_artifact && !known_paths.contains(&path) {
            if let Ok(true) = remove_file_with_retry(&path) {
                *removed += 1;
            }
        }
    }

    Ok(())
}

fn is_izanagi_managed_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".part")
        || lower.ends_with(".tmp")
        || lower.ends_with(".m4s")
        || lower == "init.mp4"
    {
        return true;
    }
    if lower.ends_with(".jpg") {
        // Apenas miniaturas gerenciadas dentro de `thumbs/`.
        return path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|p| p.eq_ignore_ascii_case("thumbs"))
            .unwrap_or(false);
    }
    false
}

fn cleanup_empty_sessions(
    conn: &mut Connection,
    managed_root: &ManagedBufferRoot,
) -> Result<usize, StoreError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut targets = Vec::<(i64, String)>::new();
    {
        let mut stmt = tx.prepare(
            "SELECT sess.session_id, sess.init_path
             FROM sessions sess
             WHERE sess.state IN ('closed', 'interrupted')
               AND NOT EXISTS (SELECT 1 FROM segments s WHERE s.session_id = sess.session_id)
               AND NOT EXISTS (
                 SELECT 1 FROM exports e
                 WHERE e.session_id = sess.session_id
                   AND e.state IN ('planning', 'awaiting_tail', 'queued', 'remuxing')
               )",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for r in rows {
            targets.push(r?);
        }
    }

    for (session_id, _) in &targets {
        tx.execute(
            "DELETE FROM sessions WHERE session_id = ?1",
            params![session_id],
        )?;
    }
    tx.commit()?;

    for (_, init_path) in &targets {
        if let Ok(init_abs) = managed_root.resolve_safe_rel_path(init_path) {
            let _ = remove_file_with_retry(&init_abs);
            if let Some(session_dir) = init_abs.parent() {
                let _ = remove_dir_if_empty(&session_dir.join("thumbs"));
                let _ = remove_dir_if_empty(session_dir);
            }
        }
    }

    Ok(targets.len())
}

fn cleanup_partial_export_outputs(local_path: &str) {
    for suffix in [".part", ".tmp"] {
        let candidate = PathBuf::from(format!("{local_path}{suffix}"));
        if candidate.is_file() {
            let _ = remove_file_with_retry(&candidate);
        }
    }
}

fn read_and_verify_file(
    path: &Path,
    max_fragment_bytes: u64,
) -> Result<crate::media::VerifiedFragment, StoreError> {
    let meta = fs::symlink_metadata(path).map_err(|e| StoreError::Io(e.to_string()))?;
    if is_reparse_or_symlink(&meta) {
        return Err(StoreError::UnsafePath(format!(
            "symlink/reparse point rejeitado: {}",
            path.display()
        )));
    }
    let len = meta.len();
    if len == 0 || len > max_fragment_bytes {
        return Err(StoreError::FragmentTooLarge {
            actual: len,
            max: max_fragment_bytes,
        });
    }
    let bytes = fs::read(path).map_err(|e| StoreError::Io(e.to_string()))?;
    let verified = parse_and_verify_fragment_m4s(&bytes)?;
    Ok(verified)
}

fn load_segments_by_state(conn: &Connection, state: &str) -> Result<Vec<SegmentRow>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT segment_id, session_id, seq, run_no, start_ms, end_ms,
                start_utc_ms, end_utc_ms, rel_path, size_bytes, checksum,
                source_mask, audio_trim_json, metadata_version
         FROM segments
         WHERE state = ?1
         ORDER BY session_id ASC, seq ASC",
    )?;
    let rows = stmt.query_map(params![state], |r| {
        Ok(SegmentRow {
            segment_id: r.get(0)?,
            session_id: r.get(1)?,
            seq: r.get::<_, i64>(2)? as u32,
            run_no: r.get::<_, i64>(3)? as u32,
            start_ms: r.get::<_, i64>(4)? as u64,
            end_ms: r.get::<_, i64>(5)? as u64,
            start_utc_ms: r.get(6)?,
            end_utc_ms: r.get(7)?,
            rel_path: r.get(8)?,
            size_bytes: r.get::<_, i64>(9)? as u64,
            checksum: r.get(10)?,
            source_mask: r.get::<_, i64>(11)? as u8,
            audio_trim_json: r.get(12)?,
            metadata_version: r.get(13)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn load_thumbnail_paths_for_segment(
    conn: &Connection,
    segment_id: i64,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare("SELECT rel_path FROM thumbnails WHERE segment_id = ?1")?;
    let rows = stmt.query_map(params![segment_id], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn load_thumbnail_rows_for_segment(
    conn: &Connection,
    segment_id: i64,
) -> Result<Vec<(i64, String)>, StoreError> {
    let mut stmt =
        conn.prepare("SELECT thumbnail_id, rel_path FROM thumbnails WHERE segment_id = ?1")?;
    let rows = stmt.query_map(params![segment_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn load_active_exports(conn: &Connection) -> Result<Vec<ExportRow>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT export_id, session_id, local_path, state, tail_snapshot_path
         FROM exports
         WHERE state IN ('planning', 'awaiting_tail', 'queued', 'remuxing')
         ORDER BY export_id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ExportRow {
            export_id: r.get(0)?,
            session_id: r.get(1)?,
            local_path: r.get(2)?,
            state: r.get(3)?,
            tail_snapshot_path: r.get(4)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn inspect_export_pins(conn: &Connection, export_id: i64) -> Result<(usize, bool), StoreError> {
    let total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM export_segments WHERE export_id = ?1",
        params![export_id],
        |r| r.get(0),
    )?;
    let non_ready: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM export_segments es
             JOIN segments s ON s.segment_id = es.segment_id
             WHERE es.export_id = ?1 AND s.state <> 'ready'
             LIMIT 1",
            params![export_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok((total.max(0) as usize, non_ready.is_none()))
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}
