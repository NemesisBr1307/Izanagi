use crate::engine::actor::BreakReason;
use crate::media::{
    build_fragment_m4s, build_init_segment, parse_and_verify_fragment_m4s, validate_init_segment,
    AudioTrimMap, FragmentMetadataInput, FragmentPrivateMetadata, InitSegmentConfig,
    TrackFragmentData,
};
use crate::store::index::{
    NewThumbnailParams, PrepareSegmentParams, ReserveSegmentParams, StoreError, StoreIndex,
};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::Duration;

/// Subdiretório dedicado do Izanagi dentro da pasta escolhida pelo usuário (seção 7.1).
pub const BUFFER_SUBDIR: &str = "IzanagiBuffer";
/// Marcador de posse gravado na raiz exclusiva `<buffer_root>/IzanagiBuffer/<uuid>/`.
pub const OWNERSHIP_MARKER_FILENAME: &str = ".izanagi-buffer-marker.json";
/// Tamanho máximo aceito por fragmento individual `.m4s` (32 MiB, seção 7.2).
pub const MAX_FRAGMENT_BYTES: u64 = 32 * 1024 * 1024;
/// Limite estrito de tamanho do snapshot temporário de cauda do `SaveLast` (32 MiB, seção 8.2).
pub const MAX_TAIL_SNAPSHOT_BYTES: u64 = MAX_FRAGMENT_BYTES;
/// Versão do marcador de posse da raiz do buffer.
pub const OWNERSHIP_MARKER_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BufferOwnershipMarker {
    pub app: String,
    pub schema_version: u32,
    pub buffer_uuid: String,
}

/// Raiz exclusiva de buffer (`<base_root>/IzanagiBuffer/<uuid>/`) validada com marcador de posse
/// e proteção contra travessia `..`, UNC, symlinks e reparse points NTFS (seções 7.1 e 7.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedBufferRoot {
    dir: PathBuf,
    marker: BufferOwnershipMarker,
}

impl ManagedBufferRoot {
    /// O ponteiro só vale dentro da raiz configurada. Versões antigas criavam
    /// um UUID por execução; sem ponteiro, prefira o último índice com mídia.
    pub(crate) fn configured(base: &Path, home: Option<&Path>) -> Result<Self, StoreError> {
        validate_base_root_path(base)?;
        fs::create_dir_all(base).map_err(map_io_or_offline)?;
        ensure_not_reparse_or_symlink(base)?;
        let container = base.join(BUFFER_SUBDIR);
        fs::create_dir_all(&container).map_err(map_io_or_offline)?;
        ensure_not_reparse_or_symlink(&container)?;
        let pointer = home.map(|h| h.join("buffer-id"));
        let preferred = match pointer.as_ref().map(fs::read_to_string).transpose() {
            Ok(v) => v.map(|s| s.trim().to_owned()).filter(|s| validate_uuid_segment(s).is_ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(map_io_or_offline(e)),
        };
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&container).map_err(map_io_or_offline)? {
            let dir = entry.map_err(map_io_or_offline)?.path();
            if !dir.is_dir() || ensure_not_reparse_or_symlink(&dir).is_err() {
                continue;
            }
            let db = dir.join("index.sqlite");
            if !db.try_exists().map_err(map_io_or_offline)? {
                continue;
            }
            ensure_not_reparse_or_symlink(&db)?;
            let root = Self::open_existing(&dir)?;
            let uuid = &root.marker.buffer_uuid;
            if dir.file_name() != Some(std::ffi::OsStr::new(uuid)) {
                return Err(StoreError::IntegrityFailure("Identificador do buffer divergente".into()));
            }
            if Some(uuid) == preferred.as_ref() {
                return Ok(root);
            }
            candidates.push(root);
        }
        let mut ranked = Vec::new();
        for root in candidates {
            let index = StoreIndex::open_read_only(&root.dir.join("index.sqlite"))?;
            let last = index.ready_segments_summary()?.2.map(|(_, end)| end);
            ranked.push(((last, index.count_exports()?, root.dir.clone()), root));
        }
        let root = match ranked.into_iter().max_by(|a, b| a.0.cmp(&b.0)) {
            Some((_, root)) => root,
            None => Self::initialize(base, preferred.as_deref())?,
        };
        if let Some(path) = pointer {
            fs::create_dir_all(path.parent().unwrap()).map_err(map_io_or_offline)?;
            fs::write(path, &root.marker.buffer_uuid).map_err(map_io_or_offline)?;
        }
        Ok(root)
    }

    /// Inicializa ou reabre `<base_root>/IzanagiBuffer/<uuid>/`, gravando o marcador de posse
    /// com escrita atômica + `sync_all`.
    pub fn initialize(base_root: &Path, explicit_uuid: Option<&str>) -> Result<Self, StoreError> {
        validate_base_root_path(base_root)?;
        if base_root.exists() {
            ensure_not_reparse_or_symlink(base_root)?;
        }

        let uuid = match explicit_uuid {
            Some(u) => {
                validate_uuid_segment(u)?;
                u.to_string()
            }
            None => generate_buffer_uuid()?,
        };

        let container_dir = base_root.join(BUFFER_SUBDIR);
        fs::create_dir_all(&container_dir).map_err(map_io_or_offline)?;
        ensure_not_reparse_or_symlink(&container_dir)?;

        let managed_dir = container_dir.join(&uuid);
        fs::create_dir_all(&managed_dir).map_err(map_io_or_offline)?;
        ensure_not_reparse_or_symlink(&managed_dir)?;

        let marker_path = managed_dir.join(OWNERSHIP_MARKER_FILENAME);
        let marker = if marker_path.exists() {
            ensure_not_reparse_or_symlink(&marker_path)?;
            let loaded = read_and_validate_marker(&marker_path)?;
            if loaded.buffer_uuid != uuid {
                return Err(StoreError::IntegrityFailure(format!(
                    "buffer_uuid no marcador ({}) diverge do diretório ({uuid})",
                    loaded.buffer_uuid
                )));
            }
            loaded
        } else {
            let marker = BufferOwnershipMarker {
                app: crate::APP_NAME.to_string(),
                schema_version: OWNERSHIP_MARKER_SCHEMA_VERSION,
                buffer_uuid: uuid,
            };
            let payload = serde_json::to_vec_pretty(&marker)
                .map_err(|e| StoreError::Io(format!("falha ao serializar marcador: {e}")))?;
            let tmp_path = managed_dir.join(format!("{OWNERSHIP_MARKER_FILENAME}.tmp"));
            write_new_file_synced(&tmp_path, &payload)?;
            rename_without_overwrite(&tmp_path, &marker_path).map_err(|err| {
                let _ = fs::remove_file(&tmp_path);
                err
            })?;
            marker
        };

        Ok(Self {
            dir: managed_dir,
            marker,
        })
    }

    /// Abre uma raiz exclusiva já existente, validando presença do volume, reparse points e marcador.
    pub fn open_existing(managed_dir: &Path) -> Result<Self, StoreError> {
        validate_base_root_path(managed_dir)?;
        if !managed_dir.exists() {
            return Err(StoreError::VolumeOffline(format!(
                "diretório gerenciado ausente ou volume desconectado: {}",
                managed_dir.display()
            )));
        }
        ensure_not_reparse_or_symlink(managed_dir)?;
        let marker_path = managed_dir.join(OWNERSHIP_MARKER_FILENAME);
        if !marker_path.exists() {
            return Err(StoreError::IntegrityFailure(format!(
                "marcador de posse ausente em {}",
                managed_dir.display()
            )));
        }
        ensure_not_reparse_or_symlink(&marker_path)?;
        let marker = read_and_validate_marker(&marker_path)?;
        Ok(Self {
            dir: managed_dir.to_path_buf(),
            marker,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn dir_string(&self) -> String {
        self.dir.to_string_lossy().to_string()
    }

    pub fn marker(&self) -> &BufferOwnershipMarker {
        &self.marker
    }

    /// Verifica rapidamente se o volume e o marcador de posse continuam acessíveis.
    pub fn ensure_online(&self) -> Result<(), StoreError> {
        if !self.dir.exists() {
            return Err(StoreError::VolumeOffline(format!(
                "volume do buffer indisponível: {}",
                self.dir.display()
            )));
        }
        ensure_not_reparse_or_symlink(&self.dir)?;
        let marker_path = self.dir.join(OWNERSHIP_MARKER_FILENAME);
        if !marker_path.exists() {
            return Err(StoreError::VolumeOffline(format!(
                "marcador de posse inacessível em {}",
                self.dir.display()
            )));
        }
        ensure_not_reparse_or_symlink(&marker_path)?;
        Ok(())
    }

    /// Resolve `rel_path` garantindo estritamente que permaneça dentro da raiz exclusiva,
    /// sem `..`, sem prefixos/raízes absolutas e sem atravessar symlinks ou reparse points.
    pub fn resolve_safe_rel_path(&self, rel_path: &str) -> Result<PathBuf, StoreError> {
        let trimmed = rel_path.trim();
        if trimmed.is_empty() {
            return Err(StoreError::UnsafePath("rel_path vazio".to_string()));
        }
        if trimmed.contains('\0') {
            return Err(StoreError::UnsafePath(
                "rel_path contém byte nulo".to_string(),
            ));
        }
        if trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
            return Err(StoreError::UnsafePath(format!(
                "rel_path UNC rejeitado: {rel_path}"
            )));
        }

        let normalized = trimmed.replace('\\', "/");
        let rel = Path::new(&normalized);
        if rel.is_absolute() {
            return Err(StoreError::UnsafePath(format!(
                "rel_path absoluto rejeitado: {rel_path}"
            )));
        }

        let mut current = self.dir.clone();
        ensure_not_reparse_or_symlink(&current)?;

        let mut component_count = 0usize;
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    if s.is_empty() || s.contains(':') {
                        return Err(StoreError::UnsafePath(format!(
                            "componente inválido em rel_path: {rel_path}"
                        )));
                    }
                    current.push(seg);
                    if current.exists() || fs::symlink_metadata(&current).is_ok() {
                        ensure_not_reparse_or_symlink(&current)?;
                    }
                    component_count += 1;
                }
                Component::ParentDir
                | Component::RootDir
                | Component::Prefix(_)
                | Component::CurDir => {
                    return Err(StoreError::UnsafePath(format!(
                        "travessia ou componente proibido em rel_path: {rel_path}"
                    )));
                }
            }
        }

        if component_count == 0 {
            return Err(StoreError::UnsafePath(format!(
                "rel_path sem componentes válidos: {rel_path}"
            )));
        }

        Ok(current)
    }

    /// Garante a existência de um subdiretório relativo seguro dentro da raiz exclusiva.
    pub fn ensure_safe_subdir(&self, rel_dir: &str) -> Result<PathBuf, StoreError> {
        let abs = self.resolve_safe_rel_path(rel_dir)?;
        fs::create_dir_all(&abs).map_err(map_io_or_offline)?;
        ensure_not_reparse_or_symlink(&abs)?;
        Ok(abs)
    }

    /// Abre um arquivo relativo em modo somente leitura validando `ensure_online`, resolução segura,
    /// ausência de symlinks/junctions/reparse points e ancestralidade/volume pelo **mesmo handle**
    /// aberto (sem reabrir por caminho após validar — Spec §5.1).
    pub fn open_verified_read_handle(&self, rel_path: &str) -> Result<(fs::File, u64), StoreError> {
        self.ensure_online()?;
        let abs = self.resolve_safe_rel_path(rel_path)?;

        #[cfg(windows)]
        {
            use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::Storage::FileSystem::{
                GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED,
            };

            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

            fn final_path_of_handle(file: &fs::File) -> Result<String, StoreError> {
                let handle = HANDLE(file.as_raw_handle() as *mut std::ffi::c_void);
                let mut buf = vec![0u16; 1024];
                loop {
                    let len = unsafe {
                        GetFinalPathNameByHandleW(handle, &mut buf, FILE_NAME_NORMALIZED)
                    };
                    if len == 0 {
                        return Err(map_io_or_offline(std::io::Error::last_os_error()));
                    }
                    let needed = len as usize;
                    if needed < buf.len() {
                        return Ok(String::from_utf16_lossy(&buf[..needed]));
                    }
                    buf.resize(needed + 1, 0);
                }
            }

            let file = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&abs)
                .map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        StoreError::NotFound("arquivo de mídia ausente no buffer".to_string())
                    } else {
                        map_io_or_offline(err)
                    }
                })?;

            let meta = file.metadata().map_err(map_io_or_offline)?;
            if meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return Err(StoreError::UnsafePath(
                    "handle aponta para diretório, symlink ou reparse point proibido".to_string(),
                ));
            }

            let root_handle = OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&self.dir)
                .map_err(map_io_or_offline)?;
            let root_meta = root_handle.metadata().map_err(map_io_or_offline)?;
            if (root_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                return Err(StoreError::UnsafePath(
                    "raiz do buffer é um reparse point proibido".to_string(),
                ));
            }

            let root_final = final_path_of_handle(&root_handle)?.to_ascii_lowercase();
            let file_final = final_path_of_handle(&file)?.to_ascii_lowercase();
            let root_prefix = if root_final.ends_with('\\') {
                root_final
            } else {
                format!("{root_final}\\")
            };
            if !file_final.starts_with(&root_prefix) {
                return Err(StoreError::UnsafePath(
                    "destino final do handle escapou da raiz ou volume do buffer".to_string(),
                ));
            }

            Ok((file, meta.len()))
        }

        #[cfg(not(windows))]
        {
            let link_meta = fs::symlink_metadata(&abs).map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    StoreError::NotFound("arquivo de mídia ausente no buffer".to_string())
                } else {
                    map_io_or_offline(err)
                }
            })?;
            if is_reparse_or_symlink_meta(&link_meta) || link_meta.is_dir() {
                return Err(StoreError::UnsafePath(
                    "alvo aponta para symlink ou diretório proibido".to_string(),
                ));
            }

            let root_canon = fs::canonicalize(&self.dir).map_err(map_io_or_offline)?;
            let file_canon = fs::canonicalize(&abs).map_err(map_io_or_offline)?;
            if !file_canon.starts_with(&root_canon) {
                return Err(StoreError::UnsafePath(
                    "caminho canônico escapou da raiz do buffer".to_string(),
                ));
            }

            let file = OpenOptions::new()
                .read(true)
                .open(&abs)
                .map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        StoreError::NotFound("arquivo de mídia ausente no buffer".to_string())
                    } else {
                        map_io_or_offline(err)
                    }
                })?;
            let meta = file.metadata().map_err(map_io_or_offline)?;
            if meta.is_dir() {
                return Err(StoreError::UnsafePath(
                    "handle aponta para diretório proibido".to_string(),
                ));
            }
            Ok((file, meta.len()))
        }
    }
}

/// Resultado da gravação atômica de `init.mp4` de uma sessão.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenInit {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub size_bytes: u64,
    pub config_hash: String,
}

/// Miniatura JPEG pronta para gravação opcional (sem `sync_all`, seção 7.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbnailPayload {
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub jpeg_bytes: Vec<u8>,
}

/// Solicitação de escrita e publicação em 3 fases de um fragmento `.m4s` real.
#[derive(Debug, Clone)]
pub struct PublishFragmentRequest {
    pub session_id: i64,
    pub seq: u32,
    pub run_no: u32,
    pub break_reason: BreakReason,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub source_mask: u8,
    pub audio_trims: AudioTrimMap,
    pub config_hash_sha256: [u8; 32],
    pub tracks: Vec<TrackFragmentData>,
    pub thumbnails: Vec<ThumbnailPayload>,
    /// Jobs `SaveLast` em `state='awaiting_tail'` que devem pinar este segmento no mesmo commit.
    pub awaiting_tail_export_ids: Vec<i64>,
}

/// Resultado da publicação concluída de um segmento `.m4s` no anel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedSegment {
    pub segment_id: i64,
    pub seq: u32,
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub size_bytes: u64,
    pub checksum: String,
    pub metadata: FragmentPrivateMetadata,
    pub thumbnails_written: usize,
}

/// Escritor atômico de `init.mp4`, fragmentos `.m4s` (com `moof` + `mdat` + caixa `uuid`) e miniaturas.
#[derive(Debug, Clone)]
pub struct SegmentWriter {
    max_fragment_bytes: u64,
}

impl Default for SegmentWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl SegmentWriter {
    pub fn new() -> Self {
        Self {
            max_fragment_bytes: MAX_FRAGMENT_BYTES,
        }
    }

    pub fn with_max_fragment_bytes(max_fragment_bytes: u64) -> Self {
        Self {
            max_fragment_bytes: max_fragment_bytes.max(1024),
        }
    }

    pub fn max_fragment_bytes(&self) -> u64 {
        self.max_fragment_bytes
    }

    /// Constrói e grava `<session_id>/init.mp4` de forma atômica (`.part` + `sync_all` + rename sem sobrescrever)
    /// e atualiza `sessions.init_bytes`.
    pub fn write_session_init(
        &self,
        index: &mut StoreIndex,
        session_id: i64,
        managed_root: &ManagedBufferRoot,
        init_cfg: &InitSegmentConfig,
    ) -> Result<WrittenInit, StoreError> {
        managed_root.ensure_online()?;

        let bytes = build_init_segment(init_cfg)?;
        let _ = validate_init_segment(&bytes)?;
        let config_hash = init_cfg.compute_config_hash_hex();

        let session_dir_rel = format!("s{session_id:06}");
        let _ = managed_root.ensure_safe_subdir(&session_dir_rel)?;

        let rel_path = format!("{session_dir_rel}/init.mp4");
        let part_rel = format!("{session_dir_rel}/init.mp4.part");
        let abs_path = managed_root.resolve_safe_rel_path(&rel_path)?;
        let part_path = managed_root.resolve_safe_rel_path(&part_rel)?;

        write_new_file_synced(&part_path, &bytes)?;
        rename_without_overwrite(&part_path, &abs_path).map_err(|err| {
            let _ = fs::remove_file(&part_path);
            err
        })?;

        let size_bytes = bytes.len() as u64;
        index.update_session_init(session_id, &rel_path, size_bytes)?;

        Ok(WrittenInit {
            rel_path,
            abs_path,
            size_bytes,
            config_hash,
        })
    }

    /// Executa a publicação em 3 fases da seção 7.2:
    /// 1) Reserva linha `state='writing'` com `metadata_version=0`.
    /// 2) Grava `.m4s.part` com framing BMFF real (`moof` + `mdat` + caixa `uuid` SHA-256) + `sync_all`.
    /// 3a) Transação de preparação mantendo `state='writing'`, gravando intervalo real, `size_bytes`,
    ///     `checksum`, `audio_trim_json` (4 faixas explícitas) e `metadata_version=1`.
    /// 3b) Renomeia `.m4s.part` -> `.m4s` sem sobrescrever, grava miniaturas opcionais (sem `sync_all`)
    ///     e promove atomicamente para `state='ready'` (com pins de `awaiting_tail`, se houver).
    pub fn write_and_publish_fragment(
        &self,
        index: &mut StoreIndex,
        managed_root: &ManagedBufferRoot,
        req: &PublishFragmentRequest,
    ) -> Result<PublishedSegment, StoreError> {
        managed_root.ensure_online()?;

        if req.session_id <= 0 {
            return Err(StoreError::InvalidState(
                "session_id deve ser positivo".to_string(),
            ));
        }

        let meta_input = FragmentMetadataInput {
            session_id: req.session_id as u64,
            seq: req.seq,
            run_no: req.run_no,
            start_ms: req.start_ms,
            end_ms: req.end_ms,
            start_utc_ms: req.start_utc_ms,
            end_utc_ms: req.end_utc_ms,
            break_reason: req.break_reason,
            source_mask: req.source_mask,
            audio_trims: req.audio_trims,
            config_hash_sha256: req.config_hash_sha256,
        };

        let built = build_fragment_m4s(&req.tracks, &meta_input)?;
        if built.size_bytes > self.max_fragment_bytes {
            return Err(StoreError::FragmentTooLarge {
                actual: built.size_bytes,
                max: self.max_fragment_bytes,
            });
        }

        let session_dir_rel = format!("s{:06}", req.session_id);
        let _ = managed_root.ensure_safe_subdir(&session_dir_rel)?;

        let rel_path = format!("{session_dir_rel}/{:06}.m4s", req.seq);
        let part_rel = format!("{session_dir_rel}/{:06}.m4s.part", req.seq);
        let final_path = managed_root.resolve_safe_rel_path(&rel_path)?;
        let part_path = managed_root.resolve_safe_rel_path(&part_rel)?;

        // Fase 1: reserva linha no SQLite em `state='writing'`.
        let segment_id = index.reserve_segment_writing(&ReserveSegmentParams {
            session_id: req.session_id,
            seq: req.seq,
            run_no: req.run_no,
            break_reason: req.break_reason,
            provisional_start_ms: req.start_ms,
            provisional_end_ms: req.end_ms,
            provisional_start_utc_ms: req.start_utc_ms,
            provisional_end_utc_ms: req.end_utc_ms,
            rel_path: rel_path.clone(),
            source_mask: req.source_mask,
        })?;

        // Fase 2: escrita em arquivo temporário `.m4s.part` com `sync_all` e fechamento.
        write_new_file_synced(&part_path, &built.bytes)?;

        // Fase 3a: transação de preparação mantendo `state='writing'`.
        if let Err(err) = index.prepare_segment(&PrepareSegmentParams {
            segment_id,
            start_ms: req.start_ms,
            end_ms: req.end_ms,
            start_utc_ms: req.start_utc_ms,
            end_utc_ms: req.end_utc_ms,
            size_bytes: built.size_bytes,
            checksum: built.file_sha256_hex.clone(),
            source_mask: req.source_mask,
            audio_trims: req.audio_trims,
        }) {
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }

        // Fase 3b (sistema de arquivos): rename atômico sem sobrescrever no mesmo volume.
        if let Err(err) = rename_without_overwrite(&part_path, &final_path) {
            let _ = fs::remove_file(&part_path);
            return Err(err);
        }

        // Miniaturas opcionais: gravadas via temporário + fechamento + rename sem `sync_all`.
        let mut thumb_records = Vec::new();
        for thumb in &req.thumbnails {
            if let Ok(params) =
                write_thumbnail_atomic_unsynced(managed_root, req.session_id, req.seq, thumb)
            {
                thumb_records.push(params);
            }
        }

        // Fase 3b (SQLite): promove `writing -> ready` e registra miniaturas + pins `awaiting_tail`.
        index.commit_segment_ready(segment_id, &thumb_records, &req.awaiting_tail_export_ids)?;

        Ok(PublishedSegment {
            segment_id,
            seq: req.seq,
            rel_path,
            abs_path: final_path,
            size_bytes: built.size_bytes,
            checksum: built.file_sha256_hex,
            metadata: built.metadata,
            thumbnails_written: thumb_records.len(),
        })
    }

    /// Grava um snapshot privado de cauda `.m4s` para um job `SaveLast` (`state='awaiting_tail'`),
    /// com limite estrito de **32 MiB** (`MAX_TAIL_SNAPSHOT_BYTES`), `sync_all`, rename atômico sem
    /// sobrescrever e autoverificação completa via caixa `uuid` antes de devolver o caminho relativo
    /// pronto para persistência em `exports.tail_snapshot_path`.
    pub fn write_save_last_tail_snapshot(
        &self,
        managed_root: &ManagedBufferRoot,
        req: &SaveLastTailSnapshotRequest,
    ) -> Result<WrittenTailSnapshot, StoreError> {
        managed_root.ensure_online()?;

        if req.session_id <= 0 || req.export_id <= 0 {
            return Err(StoreError::InvalidState(
                "session_id e export_id devem ser positivos para snapshot SaveLast".to_string(),
            ));
        }

        let meta_input = FragmentMetadataInput {
            session_id: req.session_id as u64,
            seq: req.seq,
            run_no: req.run_no,
            start_ms: req.start_ms,
            end_ms: req.end_ms,
            start_utc_ms: req.start_utc_ms,
            end_utc_ms: req.end_utc_ms,
            break_reason: req.break_reason,
            source_mask: req.source_mask,
            audio_trims: req.audio_trims,
            config_hash_sha256: req.config_hash_sha256,
        };

        let built = build_fragment_m4s(&req.tracks, &meta_input)?;
        let cap = self.max_fragment_bytes.min(MAX_TAIL_SNAPSHOT_BYTES);
        if built.size_bytes > cap {
            return Err(StoreError::FragmentTooLarge {
                actual: built.size_bytes,
                max: cap,
            });
        }

        let tails_dir_rel = format!("s{:06}/tails", req.session_id);
        let _ = managed_root.ensure_safe_subdir(&tails_dir_rel)?;

        let rel_path = format!("{tails_dir_rel}/export-{:06}.m4s", req.export_id);
        let part_rel = format!("{rel_path}.part");
        let final_path = managed_root.resolve_safe_rel_path(&rel_path)?;
        let part_path = managed_root.resolve_safe_rel_path(&part_rel)?;

        write_new_file_synced(&part_path, &built.bytes)?;

        // Autoverifica o `.part` antes de expor o caminho ao SQLite/remuxer.
        let part_bytes = fs::read(&part_path).map_err(|err| {
            let _ = fs::remove_file(&part_path);
            map_io_or_offline(err)
        })?;
        let verified = parse_and_verify_fragment_m4s(&part_bytes).map_err(|err| {
            let _ = fs::remove_file(&part_path);
            StoreError::Media(err.to_string())
        })?;
        if verified.metadata.session_id != req.session_id as u64
            || verified.metadata.config_hash_sha256 != req.config_hash_sha256
        {
            let _ = fs::remove_file(&part_path);
            return Err(StoreError::IntegrityFailure(
                "metadados do snapshot de cauda divergiram da sessão".to_string(),
            ));
        }

        rename_without_overwrite(&part_path, &final_path).map_err(|err| {
            let _ = fs::remove_file(&part_path);
            err
        })?;

        Ok(WrittenTailSnapshot {
            export_id: req.export_id,
            rel_path,
            abs_path: final_path,
            size_bytes: built.size_bytes,
            checksum: built.file_sha256_hex,
            metadata: built.metadata,
        })
    }
}

/// Solicitação de escrita de um snapshot temporário privado de cauda para `SaveLast`.
#[derive(Debug, Clone)]
pub struct SaveLastTailSnapshotRequest {
    pub export_id: i64,
    pub session_id: i64,
    pub seq: u32,
    pub run_no: u32,
    pub break_reason: BreakReason,
    pub start_ms: u64,
    pub end_ms: u64,
    pub start_utc_ms: i64,
    pub end_utc_ms: i64,
    pub source_mask: u8,
    pub audio_trims: AudioTrimMap,
    pub config_hash_sha256: [u8; 32],
    pub tracks: Vec<TrackFragmentData>,
}

/// Resultado da gravação atômica e verificada de um snapshot temporário de cauda `SaveLast`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenTailSnapshot {
    pub export_id: i64,
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub size_bytes: u64,
    pub checksum: String,
    pub metadata: FragmentPrivateMetadata,
}

/// Remove com segurança o snapshot temporário de cauda (`exports.tail_snapshot_path`) após o job
/// alcançar qualquer estado terminal (`local_ready`, `failed`, `cancelled`).
pub fn remove_tail_snapshot(
    managed_root: &ManagedBufferRoot,
    tail_rel_path: &str,
) -> Result<bool, StoreError> {
    let abs = managed_root.resolve_safe_rel_path(tail_rel_path)?;
    let removed = remove_file_with_retry(&abs)?;
    if let Some(parent) = abs.parent() {
        let _ = remove_dir_if_empty(parent);
    }
    Ok(removed)
}

/// Persiste atomicamente uma miniatura JPEG em `s<session_id>/thumbs/<seq>-<timestamp_ms>.jpg`
/// via arquivo temporário `.part` + fechamento + rename sem sobrescrever e **sem `sync_all`**
/// (seções 7.2 e 10 — compatível com limpeza de órfãos em `recovery.rs` e retenção FIFO).
pub fn write_thumbnail_atomic_unsynced(
    managed_root: &ManagedBufferRoot,
    session_id: i64,
    seq: u32,
    thumb: &ThumbnailPayload,
) -> Result<NewThumbnailParams, StoreError> {
    managed_root.ensure_online()?;
    if session_id <= 0 {
        return Err(StoreError::InvalidState(
            "session_id deve ser positivo para gravar miniatura".to_string(),
        ));
    }
    if thumb.jpeg_bytes.is_empty() || thumb.width == 0 || thumb.height == 0 {
        return Err(StoreError::InvalidState(
            "miniatura JPEG vazia ou com dimensões inválidas".to_string(),
        ));
    }

    let thumbs_dir_rel = format!("s{session_id:06}/thumbs");
    let _ = managed_root.ensure_safe_subdir(&thumbs_dir_rel)?;

    let thumb_rel = format!("{thumbs_dir_rel}/{seq:06}-{}.jpg", thumb.timestamp_ms);
    let thumb_part_rel = format!("{thumb_rel}.part");
    let thumb_final = managed_root.resolve_safe_rel_path(&thumb_rel)?;
    let thumb_part = managed_root.resolve_safe_rel_path(&thumb_part_rel)?;

    write_new_file_unsynced(&thumb_part, &thumb.jpeg_bytes)?;
    rename_without_overwrite(&thumb_part, &thumb_final).map_err(|err| {
        let _ = fs::remove_file(&thumb_part);
        err
    })?;

    Ok(NewThumbnailParams {
        timestamp_ms: thumb.timestamp_ms,
        rel_path: thumb_rel,
        size_bytes: thumb.jpeg_bytes.len() as u64,
        width: thumb.width,
        height: thumb.height,
    })
}

/// Remove um arquivo com retentativas curtas contra bloqueios transitórios de antivírus/leitor.
/// Retorna `Ok(true)` se removeu, `Ok(false)` se já não existia (`NotFound`).
pub fn remove_file_with_retry(path: &Path) -> Result<bool, StoreError> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if is_reparse_or_symlink_meta(&meta) {
            return Err(StoreError::UnsafePath(format!(
                "recusado remover symlink ou reparse point: {}",
                path.display()
            )));
        }
    }

    let backoffs_ms = [10u64, 20, 40, 80];
    for attempt in 0..=backoffs_ms.len() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) if is_retryable_delete_error(&err) && attempt < backoffs_ms.len() => {
                thread::sleep(Duration::from_millis(backoffs_ms[attempt]));
            }
            Err(err) => return Err(map_io_or_offline(err)),
        }
    }

    Ok(false)
}

/// Remove um diretório somente se estiver vazio e não for symlink/reparse point.
pub fn remove_dir_if_empty(path: &Path) -> Result<bool, StoreError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(map_io_or_offline(err)),
    };
    if is_reparse_or_symlink_meta(&meta) {
        return Err(StoreError::UnsafePath(format!(
            "recusado remover diretório symlink/reparse point: {}",
            path.display()
        )));
    }
    if !meta.is_dir() {
        return Ok(false);
    }
    let mut entries = fs::read_dir(path).map_err(map_io_or_offline)?;
    if entries.next().is_some() {
        return Ok(false);
    }
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(err) => Err(map_io_or_offline(err)),
    }
}

fn write_new_file_synced(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(map_io_or_offline)?;
    file.write_all(bytes).map_err(map_io_or_offline)?;
    file.sync_all().map_err(map_io_or_offline)?;
    Ok(())
}

fn write_new_file_unsynced(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(map_io_or_offline)?;
    file.write_all(bytes).map_err(map_io_or_offline)?;
    Ok(())
}

/// Renomeia no mesmo volume recusando sobrescrever um destino já existente (seção 7.2).
fn rename_without_overwrite(src: &Path, dst: &Path) -> Result<(), StoreError> {
    if dst.exists() || fs::symlink_metadata(dst).is_ok() {
        return Err(StoreError::InvalidState(format!(
            "destino já existe e sobrescrita é proibida: {}",
            dst.display()
        )));
    }
    fs::rename(src, dst).map_err(map_io_or_offline)
}

fn read_and_validate_marker(path: &Path) -> Result<BufferOwnershipMarker, StoreError> {
    let raw = fs::read(path).map_err(map_io_or_offline)?;
    let marker: BufferOwnershipMarker = serde_json::from_slice(&raw)
        .map_err(|e| StoreError::IntegrityFailure(format!("marcador de posse inválido: {e}")))?;
    if marker.app != crate::APP_NAME
        || marker.schema_version != OWNERSHIP_MARKER_SCHEMA_VERSION
        || marker.buffer_uuid.trim().is_empty()
    {
        return Err(StoreError::IntegrityFailure(
            "conteúdo do marcador de posse incompatível com o Izanagi".to_string(),
        ));
    }
    validate_uuid_segment(&marker.buffer_uuid)?;
    Ok(marker)
}

fn validate_base_root_path(path: &Path) -> Result<(), StoreError> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty() {
        return Err(StoreError::UnsafePath("raiz de buffer vazia".to_string()));
    }
    if (raw.starts_with("\\\\") && !raw.starts_with("\\\\?\\")) || raw.starts_with("//") {
        return Err(StoreError::UnsafePath(format!(
            "caminho remoto UNC não é permitido: {}",
            path.display()
        )));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(StoreError::UnsafePath(format!(
                "travessia '..' não é permitida na raiz: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn validate_uuid_segment(uuid: &str) -> Result<(), StoreError> {
    if uuid.is_empty() || uuid.len() > 64 {
        return Err(StoreError::UnsafePath(
            "buffer_uuid com comprimento inválido".to_string(),
        ));
    }
    if !uuid
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(StoreError::UnsafePath(format!(
            "buffer_uuid contém caracteres proibidos: {uuid}"
        )));
    }
    Ok(())
}

fn generate_buffer_uuid() -> Result<String, StoreError> {
    #[cfg(windows)]
    {
        crate::generate_uuid_v4().map_err(|e| StoreError::Io(e.to_string()))
    }

    #[cfg(not(windows))]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        Ok(format!("izanagi-local-{pid:08x}-{n:016x}"))
    }
}

fn ensure_not_reparse_or_symlink(path: &Path) -> Result<(), StoreError> {
    let meta = fs::symlink_metadata(path).map_err(map_io_or_offline)?;
    if is_reparse_or_symlink_meta(&meta) {
        return Err(StoreError::UnsafePath(format!(
            "symlink ou reparse point proibido no buffer: {}",
            path.display()
        )));
    }
    Ok(())
}

fn is_reparse_or_symlink_meta(meta: &fs::Metadata) -> bool {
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

fn is_retryable_delete_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    matches!(err.raw_os_error(), Some(32) | Some(33) | Some(5))
}

fn map_io_or_offline(err: std::io::Error) -> StoreError {
    // Códigos Win32 típicos de volume removido/desconectado:
    // ERROR_PATH_NOT_FOUND(3), ERROR_BAD_UNIT(20), ERROR_NOT_READY(21),
    // ERROR_DEV_NOT_EXIST(55), ERROR_DEVICE_NOT_CONNECTED(1167).
    if matches!(
        err.raw_os_error(),
        Some(20) | Some(21) | Some(55) | Some(1167)
    ) {
        return StoreError::VolumeOffline(err.to_string());
    }
    StoreError::Io(err.to_string())
}
