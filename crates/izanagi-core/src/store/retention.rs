use crate::engine::clock::{
    detect_utc_jump_ms, Clock, HNS_PER_MS, UTC_JUMP_THRESHOLD_MS,
};
use crate::engine::config::AppConfig;
use crate::store::index::{
    CreateExportPlanParams, ExportRecord, StoreError, StoreIndex,
};
use crate::store::writer::{remove_dir_if_empty, remove_file_with_retry, ManagedBufferRoot};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Prazo padrão de vida (TTL) de um plano `planning` não confirmado (60 s, seção 8.1).
pub const DEFAULT_PLAN_TTL_MS: u64 = 60_000;

/// Provedor de espaço livre no volume do buffer (injetável para testes determinísticos).
pub trait VolumeSpaceProvider: Send + Sync {
    fn query_free_bytes(&self, path: &Path) -> Result<u64, StoreError>;
}

/// Implementação nativa Windows via `GetDiskFreeSpaceExW` (seção 7.3).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsVolumeSpaceProvider;

impl VolumeSpaceProvider for OsVolumeSpaceProvider {
    fn query_free_bytes(&self, path: &Path) -> Result<u64, StoreError> {
        if !path.exists() {
            return Err(StoreError::VolumeOffline(format!(
                "caminho do buffer inacessível: {}",
                path.display()
            )));
        }

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::core::PCWSTR;
            use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut free_bytes_available: u64 = 0;
            unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR::from_raw(wide.as_ptr()),
                    Some(&mut free_bytes_available),
                    None,
                    None,
                )
            }
            .map_err(|err| StoreError::VolumeOffline(err.to_string()))?;
            Ok(free_bytes_available)
        }

        #[cfg(not(windows))]
        {
            // Fallback conservador fora do Windows (não utilizado no alvo x86_64-pc-windows-msvc).
            Ok(100 * 1_000_000_000)
        }
    }
}

/// Provedor falso de espaço livre para simular disco cheio, reserva mínima e volume desconectado.
#[derive(Debug, Clone)]
pub struct FakeVolumeSpaceProvider {
    free_bytes: Arc<AtomicU64>,
    offline: Arc<AtomicBool>,
}

impl FakeVolumeSpaceProvider {
    pub fn new(initial_free_bytes: u64) -> Self {
        Self {
            free_bytes: Arc::new(AtomicU64::new(initial_free_bytes)),
            offline: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn free_bytes(&self) -> u64 {
        self.free_bytes.load(Ordering::SeqCst)
    }

    pub fn set_free_bytes(&self, bytes: u64) {
        self.free_bytes.store(bytes, Ordering::SeqCst);
    }

    pub fn add_free_bytes(&self, delta: u64) {
        self.free_bytes.fetch_add(delta, Ordering::SeqCst);
    }

    pub fn sub_free_bytes(&self, delta: u64) {
        let mut current = self.free_bytes.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_sub(delta);
            match self.free_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::SeqCst);
    }

    pub fn is_offline(&self) -> bool {
        self.offline.load(Ordering::SeqCst)
    }
}

impl VolumeSpaceProvider for FakeVolumeSpaceProvider {
    fn query_free_bytes(&self, path: &Path) -> Result<u64, StoreError> {
        if self.offline.load(Ordering::SeqCst) || !path.exists() {
            return Err(StoreError::VolumeOffline(format!(
                "volume simulado desconectado: {}",
                path.display()
            )));
        }
        Ok(self.free_bytes.load(Ordering::SeqCst))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LivePlanLease {
    plan_id: String,
    deadline_mono_100ns: i64,
}

/// Controlador em memória dos planos `exports(state='planning')` governado estritamente pelo
/// relógio monotônico do daemon (Revisão 2.1).
///
/// O campo `expires_utc_ms` no SQLite existe apenas para recuperação pós-crash; enquanto o daemon
/// está vivo, saltos manuais do relógio UTC jamais descartam um plano antes do seu TTL monotônico.
pub struct MonotonicPlanRegistry {
    clock: Arc<dyn Clock>,
    leases: BTreeMap<i64, LivePlanLease>,
}

impl MonotonicPlanRegistry {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            leases: BTreeMap::new(),
        }
    }

    pub fn active_plan_count(&self) -> usize {
        self.leases.len()
    }

    pub fn contains_export(&self, export_id: i64) -> bool {
        self.leases.contains_key(&export_id)
    }

    /// Cria um plano `planning` com pins atômicos no SQLite e registra seu TTL monotônico.
    pub fn create_plan(
        &mut self,
        index: &mut StoreIndex,
        mut params: CreateExportPlanParams,
        ttl_ms: u64,
    ) -> Result<ExportRecord, StoreError> {
        let now_mono_100ns = self.clock.now_100ns();
        let now_utc_ms = self.clock.now_utc_ms();
        params.created_utc_ms = now_utc_ms;
        params.expires_utc_ms = now_utc_ms.saturating_add(ttl_ms as i64);

        let record = index.create_export_plan(&params)?;
        let ttl_hns = (ttl_ms as i64).saturating_mul(HNS_PER_MS);
        let deadline_mono_100ns = now_mono_100ns.saturating_add(ttl_hns);

        self.leases.insert(
            record.export_id,
            LivePlanLease {
                plan_id: params.plan_id,
                deadline_mono_100ns,
            },
        );
        Ok(record)
    }

    /// Lista `export_id` dos planos `planning` cujo TTL monotônico já venceu.
    pub fn collect_expired_plan_ids(&self) -> Vec<i64> {
        let now_mono = self.clock.now_100ns();
        self.leases
            .iter()
            .filter_map(|(&export_id, lease)| {
                if now_mono >= lease.deadline_mono_100ns {
                    Some(export_id)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Remove via `DELETE` no SQLite (cascateando `export_segments`) todos os planos vencidos
    /// segundo o relógio monotônico.
    pub fn purge_expired_plans(&mut self, index: &mut StoreIndex) -> Result<Vec<i64>, StoreError> {
        let expired = self.collect_expired_plan_ids();
        if expired.is_empty() {
            return Ok(Vec::new());
        }
        let _ = index.delete_unconfirmed_plans(&expired)?;
        for id in &expired {
            self.leases.remove(id);
        }
        Ok(expired)
    }

    /// Cancela explicitamente um plano `planning` não confirmado via `DELETE` (Revisão 2.1).
    pub fn cancel_plan(
        &mut self,
        index: &mut StoreIndex,
        export_id: i64,
    ) -> Result<bool, StoreError> {
        self.leases.remove(&export_id);
        index.delete_unconfirmed_plan(export_id)
    }

    /// Desconexão abrupta da UI: remove via `DELETE` todos os planos `planning` vivos nunca confirmados.
    pub fn on_ui_disconnected(&mut self, index: &mut StoreIndex) -> Result<usize, StoreError> {
        let all_ids: Vec<i64> = self.leases.keys().copied().collect();
        self.leases.clear();
        index.delete_unconfirmed_plans(&all_ids)
    }

    /// Confirma um plano (`planning -> queued`), checando antes o TTL monotônico.
    /// Se o TTL monotônico já venceu, executa `DELETE` do plano e retorna `StoreError::Expired`.
    pub fn confirm_plan(
        &mut self,
        index: &mut StoreIndex,
        plan_id: &str,
        request_key: &str,
    ) -> Result<i64, StoreError> {
        let now_mono = self.clock.now_100ns();
        if let Some((&export_id, lease)) = self.leases.iter().find(|(_, l)| l.plan_id == plan_id) {
            if now_mono >= lease.deadline_mono_100ns {
                self.leases.remove(&export_id);
                let _ = index.delete_unconfirmed_plan(export_id)?;
                return Err(StoreError::Expired(format!(
                    "plano {plan_id} expirou no relógio monotônico"
                )));
            }
        }

        let export_id = index.confirm_export_plan(plan_id, request_key, self.clock.now_utc_ms())?;
        self.leases.remove(&export_id);
        Ok(export_id)
    }
}

/// Relatório de uma rodada de manutenção de retenção FIFO e limpeza de sessões.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub expired_plans_deleted: usize,
    pub segments_evicted_by_time: usize,
    pub segments_evicted_by_space: usize,
    pub bytes_freed: u64,
    pub sessions_cleaned: usize,
    pub managed_bytes_after: u64,
    pub free_bytes_observed: Option<u64>,
    pub utc_jump_detected_ms: Option<i64>,
    pub utc_expiry_suspended: bool,
    pub storage_pressure: bool,
    pub volume_offline: bool,
}

/// Motor de retenção FIFO, proteção de teto/espaço livre e suspensão de expiração em salto UTC (seção 7.3).
pub struct RetentionEngine {
    clock: Arc<dyn Clock>,
    space_provider: Arc<dyn VolumeSpaceProvider>,
    plans: MonotonicPlanRegistry,
    last_mono_ms: i64,
    last_utc_ms: i64,
    utc_expiry_suspended: bool,
}

impl RetentionEngine {
    pub fn new(clock: Arc<dyn Clock>, space_provider: Arc<dyn VolumeSpaceProvider>) -> Self {
        let last_mono_ms = clock.now_monotonic_ms();
        let last_utc_ms = clock.now_utc_ms();
        let plans = MonotonicPlanRegistry::new(Arc::clone(&clock));
        Self {
            clock,
            space_provider,
            plans,
            last_mono_ms,
            last_utc_ms,
            utc_expiry_suspended: false,
        }
    }

    pub fn plans(&self) -> &MonotonicPlanRegistry {
        &self.plans
    }

    pub fn plans_mut(&mut self) -> &mut MonotonicPlanRegistry {
        &mut self.plans
    }

    pub fn is_utc_expiry_suspended(&self) -> bool {
        self.utc_expiry_suspended
    }

    /// Revalida a referência UTC após confirmação explícita, reativando expiração por idade.
    pub fn revalidate_utc_clock(&mut self) {
        self.last_mono_ms = self.clock.now_monotonic_ms();
        self.last_utc_ms = self.clock.now_utc_ms();
        self.utc_expiry_suspended = false;
    }

    /// Executa uma rodada completa de manutenção do buffer circular:
    /// 1) Expira planos `planning` vencidos no relógio monotônico via `DELETE` (cascateando pins).
    /// 2) Consulta presença e espaço livre do volume; se desconectado, sinaliza `volume_offline`.
    /// 3) Detecta salto de relógio UTC (`>= 5 s`) suspendendo expiração por idade mas mantendo teto/reserva.
    /// 4) Remove FIFO por idade (se não suspenso) e por teto de bytes / piso de espaço livre,
    ///    sempre pulando segmentos pinados por `planning`, `awaiting_tail`, `queued` ou `remuxing`.
    /// 5) Limpa `init.mp4` e diretórios vazios de sessões fechadas sem mídia nem reservas ativas,
    ///    preservando qualquer arquivo desconhecido.
    pub fn run_maintenance(
        &mut self,
        index: &mut StoreIndex,
        config: &AppConfig,
        managed_root: &ManagedBufferRoot,
        upcoming_reserve_bytes: u64,
    ) -> Result<MaintenanceReport, StoreError> {
        let mut report = MaintenanceReport::default();

        // 1) Expiração monotônica dos planos `planning` não confirmados (sempre ativa e imune a salto UTC).
        let expired_ids = self.plans.purge_expired_plans(index)?;
        report.expired_plans_deleted = expired_ids.len();

        // 2) Verificação do volume e leitura de espaço livre.
        if let Err(StoreError::VolumeOffline(_)) = managed_root.ensure_online() {
            report.volume_offline = true;
            report.storage_pressure = true;
            report.utc_expiry_suspended = self.utc_expiry_suspended;
            report.managed_bytes_after = index.total_managed_bytes()?;
            return Ok(report);
        }

        let mut free_bytes = match self.space_provider.query_free_bytes(managed_root.dir()) {
            Ok(bytes) => bytes,
            Err(StoreError::VolumeOffline(_)) => {
                report.volume_offline = true;
                report.storage_pressure = true;
                report.utc_expiry_suspended = self.utc_expiry_suspended;
                report.managed_bytes_after = index.total_managed_bytes()?;
                return Ok(report);
            }
            Err(err) => return Err(err),
        };

        // 3) Detecção de salto manual/NTP no relógio UTC.
        let curr_mono_ms = self.clock.now_monotonic_ms();
        let curr_utc_ms = self.clock.now_utc_ms();
        if let Some(drift_ms) = detect_utc_jump_ms(
            self.last_mono_ms,
            curr_mono_ms,
            self.last_utc_ms,
            curr_utc_ms,
            UTC_JUMP_THRESHOLD_MS,
        ) {
            self.utc_expiry_suspended = true;
            report.utc_jump_detected_ms = Some(drift_ms);
        }
        self.last_mono_ms = curr_mono_ms;
        self.last_utc_ms = curr_utc_ms;
        report.utc_expiry_suspended = self.utc_expiry_suspended;

        // 4a) Limpeza FIFO por janela de retenção (somente quando o relógio UTC não saltou).
        if !self.utc_expiry_suspended {
            let retention_ms = (config.retention_secs as i64).saturating_mul(1_000);
            // Ao reservar para a captura, só tempo gravado consome retenção.
            // Manutenção explícita por idade conserva a política UTC.
            let cutoff = if upcoming_reserve_bytes > 0 {
                index.recorded_cutoff(retention_ms)?
            } else {
                Some(curr_utc_ms.saturating_sub(retention_ms))
            };

            while let Some(cutoff_utc_ms) = cutoff {
                let expired_now = self.plans.collect_expired_plan_ids();
                let Some(seg) =
                    index.select_and_mark_deleting_oldest(&expired_now, Some(cutoff_utc_ms))?
                else {
                    break;
                };
                for id in &expired_now {
                    self.plans.leases.remove(id);
                }

                let freed = delete_segment_files_and_finalize(index, managed_root, &seg)?;
                report.segments_evicted_by_time += 1;
                report.bytes_freed = report.bytes_freed.saturating_add(freed);
                free_bytes = free_bytes.saturating_add(freed);
            }
        }

        // 4b) Proteção rígida de teto de bytes e piso de espaço livre (sempre ativa).
        let mut managed_bytes = index.total_managed_bytes()?;
        let free_floor = config
            .min_free_reserve_bytes
            .saturating_add(upcoming_reserve_bytes);

        loop {
            let over_cap = managed_bytes.saturating_add(upcoming_reserve_bytes)
                > config.max_buffer_bytes;
            let below_free_floor = free_bytes < free_floor;
            if !over_cap && !below_free_floor {
                break;
            }

            let expired_now = self.plans.collect_expired_plan_ids();
            let Some(seg) = index.select_and_mark_deleting_oldest(&expired_now, None)? else {
                // Não há mais segmentos `ready` sem pin: entra em pressão de armazenamento.
                report.storage_pressure = true;
                break;
            };
            for id in &expired_now {
                self.plans.leases.remove(id);
            }

            let freed = delete_segment_files_and_finalize(index, managed_root, &seg)?;
            report.segments_evicted_by_space += 1;
            report.bytes_freed = report.bytes_freed.saturating_add(freed);
            free_bytes = free_bytes.saturating_add(freed);
            managed_bytes = index.total_managed_bytes()?;
        }

        // 5) Remoção de sessões fechadas/interrompidas sem mídia nem reservas ativas.
        let cleaned_sessions = index.cleanup_empty_closed_sessions()?;
        for target in &cleaned_sessions {
            if let Ok(init_abs) = managed_root.resolve_safe_rel_path(&target.init_path) {
                if let Ok(removed) = remove_file_with_retry(&init_abs) {
                    if removed {
                        // Tenta remover `thumbs/` e o diretório da sessão apenas se estiverem vazios.
                        if let Some(session_dir) = init_abs.parent() {
                            let _ = remove_dir_if_empty(&session_dir.join("thumbs"));
                            let _ = remove_dir_if_empty(session_dir);
                        }
                    }
                }
            }
        }
        report.sessions_cleaned = cleaned_sessions.len();
        report.managed_bytes_after = index.total_managed_bytes()?;
        report.free_bytes_observed = Some(free_bytes);

        Ok(report)
    }
}

fn delete_segment_files_and_finalize(
    index: &mut StoreIndex,
    managed_root: &ManagedBufferRoot,
    seg: &crate::store::index::DeletingSegment,
) -> Result<u64, StoreError> {
    let mut freed_bytes = 0u64;

    let seg_abs = managed_root.resolve_safe_rel_path(&seg.rel_path)?;
    let actual_seg_len = std::fs::symlink_metadata(&seg_abs)
        .map(|m| m.len())
        .unwrap_or(seg.size_bytes);
    if remove_file_with_retry(&seg_abs)? {
        freed_bytes = freed_bytes.saturating_add(actual_seg_len);
    }

    for thumb_rel in &seg.thumbnail_rel_paths {
        if let Ok(thumb_abs) = managed_root.resolve_safe_rel_path(thumb_rel) {
            let thumb_len = std::fs::symlink_metadata(&thumb_abs)
                .map(|m| m.len())
                .unwrap_or(0);
            if remove_file_with_retry(&thumb_abs)? {
                freed_bytes = freed_bytes.saturating_add(thumb_len);
            }
        }
    }

    index.finalize_deleted_segment(seg.segment_id)?;
    Ok(freed_bytes)
}
