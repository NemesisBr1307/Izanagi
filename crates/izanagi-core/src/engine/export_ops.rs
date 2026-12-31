use crate::detect::rules::{normalize_exe_key, CatalogGameRule};
use crate::engine::actor::BreakReason;
use crate::engine::config::AppConfig;
use crate::media::{
    hex_to_32_bytes, parse_and_verify_fragment_m4s, plan_remux_selection, AudioFragmentSegmenter,
    AudioTrimMap, MultiRunStrategy, RemuxError, RemuxOutputReport, RemuxSourceFragment,
    VideoFragmentAssembler,
};
use crate::store::index::{
    ExportDbState, ExportMode, SegmentDbState, SegmentRecord, StoreError, StoreIndex,
};
use crate::store::retention::MonotonicPlanRegistry;
use crate::store::writer::{
    remove_tail_snapshot, ManagedBufferRoot, SaveLastTailSnapshotRequest, SegmentWriter,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// Serviços opcionais controlados exclusivamente pelas features `discord-rpc` e `drive` do `izanagi-core`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionalService {
    Discord,
    GoogleDrive,
}

impl OptionalService {
    pub const fn feature_name(self) -> &'static str {
        match self {
            Self::Discord => "discord-rpc",
            Self::GoogleDrive => "drive",
        }
    }
}

/// Ação do usuário para um executável inédito sugerido pela heurística de tela cheia.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestedGameAction {
    AllowAndRecord,
    Block,
    Ignore,
}

/// Informações sobre um jogo inédito aguardando confirmação explícita na UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestedGameInfo {
    pub exe_key: String,
    pub display_name: String,
    #[serde(default)]
    pub has_graphics_dll: bool,
    #[serde(default)]
    pub has_audio_activity: bool,
}

/// Descritor leve de uma miniatura 320×180 retornado por consultas de timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbnailDescriptor {
    pub thumbnail_id: i64,
    pub segment_id: i64,
    pub session_id: i64,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
}

/// Referência de um segmento `.m4s` pronto resolvida pelo núcleo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSegmentMedia {
    pub segment_id: i64,
    pub seq: u32,
    pub run_no: u32,
    pub start_ms: u64,
    pub end_ms: u64,
    pub abs_path: String,
}

/// Layout de mídia de uma sessão (`init.mp4` + lista ordenada de segmentos `.m4s` `ready`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMediaLayoutInfo {
    pub session_id: i64,
    pub init_abs_path: String,
    pub width: u32,
    pub height: u32,
    pub segments: Vec<SessionSegmentMedia>,
}

/// Resultado de planejamento de exportação com pré-roll de IDR e pins reservados.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedExportSummary {
    pub export_id: i64,
    pub plan_id: String,
    pub request_key: String,
    pub requested_in_ms: u64,
    pub requested_out_ms: u64,
    pub actual_in_ms: u64,
    pub actual_out_ms: u64,
    pub compacted_pause_ms: u64,
    pub run_count: usize,
    pub pinned_segment_ids: Vec<i64>,
    pub estimated_output_bytes: u64,
    pub requires_multi_run_confirmation: bool,
}

/// Margem de pré-roll (20 s, cobrindo 3–4+ segmentos de ~5 s) aplicada antes de `in_ms`
/// ao pré-filtrar arquivos `.m4s` para `PlanExport`, garantindo que a busca do IDR anterior
/// nunca falhe mesmo em GOPs longos, sem abrir centenas de segmentos distantes.
pub const PLAN_EXPORT_PREROLL_MS: u64 = 20_000;
/// Margem pós-roll (5 s) após `out_ms` para cobrir amostras de borda direita/áudio.
pub const PLAN_EXPORT_POSTROLL_MS: u64 = 5_000;

/// Pré-filtra os segmentos `ready` de uma sessão para a janela `[in_ms - 20s, out_ms + 5s]`,
/// sempre incluindo também o último segmento estritamente anterior a `in_ms` em cada `run_no`
/// presente na janela. Se o filtro resultar vazio (ex.: intervalos sintéticos), retorna todos.
pub fn filter_candidate_segments_for_plan(
    ready_segments: &[SegmentRecord],
    in_ms: u64,
    out_ms: u64,
) -> Vec<SegmentRecord> {
    if ready_segments.is_empty() {
        return Vec::new();
    }
    let window_start = in_ms.saturating_sub(PLAN_EXPORT_PREROLL_MS);
    let window_end = out_ms.saturating_add(PLAN_EXPORT_POSTROLL_MS);

    let mut ordered: Vec<SegmentRecord> = ready_segments.to_vec();
    ordered.sort_by_key(|s| (s.run_no, s.seq, s.start_ms));

    let mut include_ids = BTreeSet::new();
    let mut prev_before_in_by_run: BTreeMap<u32, i64> = BTreeMap::new();
    let mut runs_in_window = BTreeSet::new();

    for seg in &ordered {
        if seg.end_ms <= in_ms {
            prev_before_in_by_run.insert(seg.run_no, seg.segment_id);
        }
        if seg.end_ms >= window_start && seg.start_ms <= window_end {
            include_ids.insert(seg.segment_id);
            runs_in_window.insert(seg.run_no);
        }
    }

    for run_no in runs_in_window {
        if let Some(&prev_id) = prev_before_in_by_run.get(&run_no) {
            include_ids.insert(prev_id);
        }
    }

    let filtered: Vec<SegmentRecord> = ordered
        .into_iter()
        .filter(|s| include_ids.contains(&s.segment_id))
        .collect();
    if filtered.is_empty() {
        ready_segments.to_vec()
    } else {
        filtered
    }
}

pub(super) fn save_sealed_history(
    index: &mut StoreIndex, config: &AppConfig, seconds: u32, now: i64,
) -> Result<i64, StoreError> {
    let (session_id, game_name, out_ms) = index.save_last_target()?.ok_or_else(||
        StoreError::InvalidState(format!("Ainda não há nenhuma gravação disponível para salvar os últimos {seconds} s."))
    )?;
    let in_ms = out_ms.saturating_sub(u64::from(seconds) * 1000);
    let ready = index.list_ready_segments_for_session(session_id)?;
    let ids = select_ready_segment_ids_for_save_last(&ready, in_ms, out_ms);
    if ids.is_empty() {
        return Err(StoreError::Expired("O trecho saiu do buffer durante o salvamento.".into()));
    }
    let path = crate::media::build_unique_export_path(
        &config.export_root, &game_name, ExportMode::Mixed,
        &crate::media::format_local_timestamp_for_filename(),
    );
    let job = index.create_save_last_export(&crate::store::CreateSaveLastParams {
        request_key: crate::generate_request_key_hex().map_err(|e| StoreError::Io(e.to_string()))?,
        session_id, game_name, in_ms, out_ms, mode: ExportMode::Mixed,
        local_path: path.to_string_lossy().into_owned(), created_utc_ms: now,
        ready_segment_ids: ids, tail_snapshot_path: None,
    })?;
    index.promote_awaiting_tail_to_queued(job.export_id, None, &[], now)?;
    Ok(job.export_id)
}

/// Seleciona os segmentos `ready` que intersectam `[in_ms, out_ms)` para `SaveLast`,
/// incluindo o segmento imediatamente anterior do mesmo `run_no` na fronteira esquerda.
pub fn select_ready_segment_ids_for_save_last(
    ready_segments: &[SegmentRecord],
    in_ms: u64,
    out_ms: u64,
) -> Vec<i64> {
    let mut selected = Vec::new();
    let mut first_intersecting_idx: Option<usize> = None;

    for (idx, seg) in ready_segments.iter().enumerate() {
        if seg.end_ms > in_ms && seg.start_ms < out_ms {
            if first_intersecting_idx.is_none() {
                first_intersecting_idx = Some(idx);
            }
            selected.push(seg.segment_id);
        }
    }

    if let Some(first_idx) = first_intersecting_idx {
        if first_idx > 0 {
            let prev = &ready_segments[first_idx - 1];
            let first = &ready_segments[first_idx];
            if prev.run_no == first.run_no && !selected.contains(&prev.segment_id) {
                selected.insert(0, prev.segment_id);
            }
        }
    }
    selected
}

/// Converte registros `SegmentRecord` em `RemuxSourceFragment` validando caminhos no `ManagedBufferRoot`.
pub fn segments_to_remux_sources(
    managed_root: &ManagedBufferRoot,
    segments: &[SegmentRecord],
) -> Result<Vec<RemuxSourceFragment>, StoreError> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        let abs = managed_root.resolve_safe_rel_path(&seg.rel_path)?;
        let audio_trims = match seg.audio_trim_json.as_deref() {
            Some(raw) => AudioTrimMap::from_json(raw)?,
            None => AudioTrimMap::default(),
        };
        let break_reason = match seg.break_reason.as_str() {
            "initial" => BreakReason::Initial,
            "focus" => BreakReason::Focus,
            "loss" => BreakReason::Loss,
            "device" => BreakReason::Device,
            other => {
                return Err(StoreError::InvalidState(format!(
                    "break_reason desconhecido: {other}"
                )))
            }
        };
        out.push(RemuxSourceFragment {
            segment_id: Some(seg.segment_id),
            seq: seg.seq,
            run_no: seg.run_no,
            break_reason,
            start_ms: seg.start_ms,
            end_ms: seg.end_ms,
            audio_trims,
            path: abs,
            is_tail_snapshot: false,
        });
    }
    Ok(out)
}

/// Verifica se existe algum plano/job ativo (`planning`, `awaiting_tail`, `queued`, `remuxing`)
/// que impeça a troca a quente de `buffer_root`. Retorna `Ok(())` se livre ou `Err(ids)` com
/// os IDs de exportação bloqueantes ordenados.
pub fn check_buffer_root_swap_blockers(
    index: &mut StoreIndex,
    plans: &mut MonotonicPlanRegistry,
    running_export_id: Option<i64>,
) -> Result<Vec<i64>, StoreError> {
    // Purga antes planos expirados no relógio monotônico para não gerar falsos positivos.
    let _ = plans.purge_expired_plans(index);
    let mut blockers: BTreeSet<i64> = index.list_active_export_ids()?.into_iter().collect();
    if let Some(id) = running_export_id {
        blockers.insert(id);
    }
    Ok(blockers.into_iter().collect())
}

/// Aplica a decisão do usuário sobre um jogo inédito sugerido (`AllowAndRecord`, `Block`, `Ignore`)
/// retornando a nova configuração validada e, quando autorizado, o par `(exe_key, display_name)`.
pub fn apply_suggested_game_action(
    current: &AppConfig,
    exe_key: &str,
    display_name: &str,
    action: SuggestedGameAction,
) -> Result<(AppConfig, Option<(String, String)>), String> {
    let norm_key = normalize_exe_key(exe_key);
    if norm_key.is_empty() {
        return Err("executável sugerido inválido".to_string());
    }
    let clean_name = if display_name.trim().is_empty() {
        norm_key.clone()
    } else {
        display_name.trim().to_string()
    };

    match action {
        SuggestedGameAction::Ignore => Ok((current.clone(), None)),
        SuggestedGameAction::AllowAndRecord => {
            let mut next = current.clone();
            next.blocklist.retain(|e| normalize_exe_key(e) != norm_key);
            if !next.allowlist.iter().any(|e| normalize_exe_key(e) == norm_key) {
                next.allowlist.push(norm_key.clone());
            }
            if !next
                .known_catalog
                .iter()
                .any(|g| normalize_exe_key(&g.exe_key) == norm_key)
            {
                next.known_catalog
                    .push(CatalogGameRule::new(&norm_key, clean_name.clone()));
            }
            next.normalize();
            next.validate().map_err(|e| e.to_string())?;
            next.revision = next.revision.saturating_add(1);
            Ok((next, Some((norm_key, clean_name))))
        }
        SuggestedGameAction::Block => {
            let mut next = current.clone();
            next.allowlist.retain(|e| normalize_exe_key(e) != norm_key);
            next.known_catalog
                .retain(|g| normalize_exe_key(&g.exe_key) != norm_key);
            if !next.blocklist.iter().any(|e| normalize_exe_key(e) == norm_key) {
                next.blocklist.push(norm_key.clone());
            }
            next.normalize();
            next.validate().map_err(|e| e.to_string())?;
            next.revision = next.revision.saturating_add(1);
            Ok((next, None))
        }
    }
}

/// Captura a cauda do segmento ativo em memória (até `max_video_pts_90k`) em um snapshot temporário
/// privado por job (`<= 32 MiB`), persiste `tail_snapshot_path` ainda em `state='awaiting_tail'`
/// (seguro contra crash — nunca produz clipe truncado silenciosamente) e promove para `queued`.
#[allow(clippy::too_many_arguments)]
pub fn finalize_save_last_with_open_tail(
    writer: &SegmentWriter,
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    export_id: i64,
    video_assembler: &VideoFragmentAssembler,
    audio_segmenter: &AudioFragmentSegmenter,
    max_video_pts_90k: Option<u64>,
    source_mask: u8,
    now_utc_ms: i64,
) -> Result<Option<String>, StoreError> {
    let export = index
        .get_export(export_id)?
        .ok_or_else(|| StoreError::NotFound(format!("export {export_id}")))?;
    if export.state != ExportDbState::AwaitingTail {
        return Err(StoreError::InvalidState(format!(
            "export {export_id} não está em awaiting_tail (atual: {})",
            export.state.as_str()
        )));
    }
    let session_id = export.session_id.ok_or_else(|| {
        StoreError::InvalidState(format!("export {export_id} sem session_id associado"))
    })?;
    let session = index
        .get_session(session_id)?
        .ok_or_else(|| StoreError::NotFound(format!("sessão {session_id}")))?;
    let config_hash_sha256 = hex_to_32_bytes(&session.config_hash)?;

    let sealed_opt =
        video_assembler.snapshot_open_prefix_for_save_last(max_video_pts_90k, now_utc_ms)?;

    if let Some(sealed) = sealed_opt {
        let (audio_tracks, audio_trims) =
            audio_segmenter.snapshot_tracks_for_video_segment(&sealed);
        let mut tracks = Vec::with_capacity(1 + audio_tracks.len());
        tracks.push(sealed.video_track);
        tracks.extend(audio_tracks);

        let snap_req = SaveLastTailSnapshotRequest {
            export_id,
            session_id,
            seq: sealed.seq,
            run_no: sealed.run_no,
            break_reason: sealed.break_reason,
            start_ms: sealed.start_ms,
            end_ms: sealed.end_ms,
            start_utc_ms: sealed.start_utc_ms,
            end_utc_ms: sealed.end_utc_ms,
            source_mask,
            audio_trims,
            config_hash_sha256,
            tracks,
        };

        let written = match writer.write_save_last_tail_snapshot(managed_root, &snap_req) {
            Ok(w) => w,
            Err(err) => {
                let code = match &err {
                    StoreError::FragmentTooLarge { .. } => "tail_snapshot_exceeds_32mib",
                    _ => "tail_snapshot_write_failed",
                };
                let _ = index.transition_export_state(
                    export_id,
                    ExportDbState::Failed,
                    now_utc_ms,
                    Some(code),
                );
                return Err(err);
            }
        };

        index.set_export_tail_snapshot(export_id, &written.rel_path, now_utc_ms)?;
        index.promote_awaiting_tail_to_queued(
            export_id,
            Some(&written.rel_path),
            &[],
            now_utc_ms,
        )?;
        return Ok(Some(written.rel_path));
    }

    let pinned = index.get_export_pinned_segment_ids(export_id)?;
    if pinned.is_empty() {
        let _ = index.transition_export_state(
            export_id,
            ExportDbState::Failed,
            now_utc_ms,
            Some("save_last_no_media"),
        );
        return Err(StoreError::Expired(
            "SaveLast sem segmentos prontos nem cauda ativa".to_string(),
        ));
    }
    index.promote_awaiting_tail_to_queued(export_id, None, &[], now_utc_ms)?;
    Ok(None)
}

/// Cancela um plano ou job de exportação:
/// - Se `state='planning'`, executa `DELETE` via `MonotonicPlanRegistry` (liberando pins e `UNIQUE(local_path)`).
/// - Caso contrário (`awaiting_tail`/`queued`/`remuxing`), transita para `cancelled` (trigger libera pins)
///   e remove `tail_snapshot_path` se presente.
pub fn cancel_export_job(
    index: &mut StoreIndex,
    plans: &mut MonotonicPlanRegistry,
    managed_root: Option<&ManagedBufferRoot>,
    export_id: i64,
    now_utc_ms: i64,
) -> Result<(bool, bool), StoreError> {
    let Some(export) = index.get_export(export_id)? else {
        return Err(StoreError::NotFound(format!("export {export_id}")));
    };

    if export.state == ExportDbState::Planning {
        let deleted = plans.cancel_plan(index, export_id)?;
        return Ok((deleted, false));
    }

    index.transition_export_state(
        export_id,
        ExportDbState::Cancelled,
        now_utc_ms,
        Some("cancelled_by_user"),
    )?;

    let mut tail_removed = false;
    if let (Some(root), Some(tail_rel)) = (managed_root, export.tail_snapshot_path.as_deref()) {
        tail_removed = remove_tail_snapshot(root, tail_rel).unwrap_or(false);
    }

    Ok((false, tail_removed))
}

/// Executa o ciclo completo de remux de um job confirmado (`queued -> remuxing -> local_ready`),
/// suportando cancelamento via `AtomicBool`, deduplicando snapshot de cauda caso o segmento normal
/// já tenha sido pinado, limpando `tail_snapshot_path` e liberando pins em todo estado terminal.
pub fn execute_queued_export_job(
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    export_id: i64,
    strategy: MultiRunStrategy,
    cancel_flag: Option<&AtomicBool>,
    now_utc_ms: i64,
) -> Result<RemuxOutputReport, RemuxError> {
    let export = index
        .get_export(export_id)
        .map_err(|e| RemuxError::Io(e.to_string()))?
        .ok_or_else(|| RemuxError::InvalidRange(format!("export {export_id} não encontrado")))?;

    if export.state != ExportDbState::Queued {
        return Err(RemuxError::InvalidRange(format!(
            "export {export_id} deve estar em queued para remux (estado atual: {})",
            export.state.as_str()
        )));
    }
    let session_id = export.session_id.ok_or_else(|| {
        RemuxError::InvalidRange(format!("export {export_id} sem session_id associado"))
    })?;
    let mode =
        ExportMode::from_str(&export.mode).map_err(|e| RemuxError::InvalidRange(e.to_string()))?;

    index
        .transition_export_state(export_id, ExportDbState::Remuxing, now_utc_ms, None)
        .map_err(|e| RemuxError::Io(e.to_string()))?;

    let run_result = (|| -> Result<RemuxOutputReport, RemuxError> {
        let session = index
            .get_session(session_id)
            .map_err(|e| RemuxError::Io(e.to_string()))?
            .ok_or_else(|| RemuxError::Expired(format!("sessão {session_id} ausente")))?;
        let init_abs = managed_root
            .resolve_safe_rel_path(&session.init_path)
            .map_err(|e| RemuxError::Io(e.to_string()))?;

        let pinned_ids = index
            .get_export_pinned_segment_ids(export_id)
            .map_err(|e| RemuxError::Io(e.to_string()))?;

        let mut pinned_records = Vec::with_capacity(pinned_ids.len());
        let mut pinned_seqs = BTreeSet::new();
        for seg_id in pinned_ids {
            let seg = index
                .get_segment(seg_id)
                .map_err(|e| RemuxError::Io(e.to_string()))?
                .ok_or_else(|| RemuxError::Expired(format!("segmento pinado {seg_id} ausente")))?;
            if seg.state != SegmentDbState::Ready {
                return Err(RemuxError::Expired(format!(
                    "segmento pinado {seg_id} não está pronto ({})",
                    seg.state.as_str()
                )));
            }
            pinned_seqs.insert(seg.seq);
            pinned_records.push(seg);
        }

        let mut sources = segments_to_remux_sources(managed_root, &pinned_records)
            .map_err(|e| RemuxError::Io(e.to_string()))?;

        if let Some(tail_rel) = export.tail_snapshot_path.as_deref() {
            let tail_abs = managed_root
                .resolve_safe_rel_path(tail_rel)
                .map_err(|e| RemuxError::Io(e.to_string()))?;
            let tail_bytes = std::fs::read(&tail_abs)?;
            let verified = parse_and_verify_fragment_m4s(&tail_bytes)?;
            let expected_hash = hex_to_32_bytes(&session.config_hash)?;
            if verified.metadata.session_id != session_id as u64
                || verified.metadata.config_hash_sha256 != expected_hash
            {
                return Err(RemuxError::InvalidRange(
                    "snapshot de cauda incompatível com a sessão".to_string(),
                ));
            }
            if !pinned_seqs.contains(&verified.metadata.seq) {
                sources.push(RemuxSourceFragment {
                    segment_id: None,
                    seq: verified.metadata.seq,
                    run_no: verified.metadata.run_no,
                    break_reason: verified.metadata.break_reason,
                    start_ms: verified.metadata.start_ms,
                    end_ms: verified.metadata.end_ms,
                    audio_trims: verified.metadata.audio_trims,
                    path: tail_abs,
                    is_tail_snapshot: true,
                });
            }
        }

        let plan = match plan_remux_selection(
            &init_abs,
            &sources,
            export.in_ms,
            export.out_ms,
            mode,
            strategy,
        ) {
            Ok(plan) => plan,
            Err(RemuxError::IncompatibleMultiRun(reason))
                if strategy == MultiRunStrategy::CompactWithElst && export.plan_id.is_none() =>
            {
                crate::logging::log(format!(
                    "Exportação {export_id} (SaveLast) requer divisão por trecho (SplitByRunNo): motivo={reason}"
                ));
                plan_remux_selection(
                    &init_abs,
                    &sources,
                    export.in_ms,
                    export.out_ms,
                    mode,
                    MultiRunStrategy::SplitByRunNo,
                )?
            }
            Err(err) => return Err(err),
        };
        let mut last = std::time::Instant::now();
        let mut copied = 0u64;
        crate::media::remux::execute_with_progress(
            &plan,
            Path::new(&export.local_path),
            cancel_flag,
            &mut |n| {
                copied += n as u64;
                if last.elapsed().as_millis() >= 250 {
                    let _ = index.remux_progress(export_id, copied);
                    last = std::time::Instant::now();
                }
            },
        )
    })();

    let cleanup_tail = |root: &ManagedBufferRoot, tail: &Option<String>| {
        if let Some(rel) = tail.as_deref() {
            let _ = remove_tail_snapshot(root, rel);
        }
    };

    match run_result {
        Ok(report) => {
            let written_paths: Vec<String> = report
                .files
                .iter()
                .map(|a| a.path.to_string_lossy().to_string())
                .collect();
            if report.files.len() > 1 {
                crate::logging::log(format!(
                    "Exportação {export_id} concluída em {} partes ({:?}): {}",
                    report.files.len(),
                    report.strategy,
                    written_paths.join(", ")
                ));
            }
            let primary_checksum = report
                .files
                .first()
                .map(|a| a.sha256_hex.as_str())
                .unwrap_or("");
            let total_output_bytes: u64 = report.files.iter().map(|a| a.size_bytes).sum();
            if let Err(store_err) = index.mark_export_local_ready_with_paths(
                export_id,
                report.actual_in_ms,
                report.actual_out_ms,
                total_output_bytes,
                primary_checksum,
                &written_paths,
                now_utc_ms,
            ) {
                let _ = index.transition_export_state(
                    export_id,
                    ExportDbState::Failed,
                    now_utc_ms,
                    Some("persist_output_paths_failed"),
                );
                cleanup_tail(managed_root, &export.tail_snapshot_path);
                return Err(RemuxError::Io(store_err.to_string()));
            }
            cleanup_tail(managed_root, &export.tail_snapshot_path);
            Ok(report)
        }
        Err(RemuxError::Cancelled) => {
            let _ = index.transition_export_state(
                export_id,
                ExportDbState::Cancelled,
                now_utc_ms,
                Some("cancelled"),
            );
            cleanup_tail(managed_root, &export.tail_snapshot_path);
            Err(RemuxError::Cancelled)
        }
        Err(err) => {
            let code = match &err {
                RemuxError::Expired(_) => "expired",
                RemuxError::IncompatibleMultiRun(_) => "incompatible_multi_run",
                RemuxError::OutputAlreadyExists(_) => "output_exists",
                RemuxError::InvalidRange(_) => "invalid_range",
                _ => "remux_failed",
            };
            let _ = index.transition_export_state(
                export_id,
                ExportDbState::Failed,
                now_utc_ms,
                Some(code),
            );
            cleanup_tail(managed_root, &export.tail_snapshot_path);
            Err(err)
        }
    }
}
