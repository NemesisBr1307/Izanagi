use crate::ipc::protocol::{PreviewBatchItem, ThumbnailDescriptor};
use base64::Engine as _;
use crossbeam_channel::{bounded, Receiver, Sender};
use eframe::egui;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Teto estrito de texturas de miniaturas 160×90 simultâneas na GPU (seção 10).
pub const DEFAULT_THUMBNAIL_LRU_CAPACITY: usize = 128;
/// Capacidade da fila de pedidos de decodificação JPEG fora da thread da UI (`egui`).
pub const DEFAULT_DECODE_QUEUE_CAPACITY: usize = 64;

/// Estatísticas determinísticas do cache LRU de miniaturas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThumbnailCacheStats {
    pub capacity: usize,
    pub len: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub gone_entries: usize,
}

/// Cache LRU com teto estrito de entradas (ex.: 128 texturas na GPU).
/// Genérico sobre `V` para permitir uso com `egui::TextureHandle` em produção e handles instrumentados
/// em testes determinísticos sem GPU.
#[derive(Debug)]
pub struct ThumbnailLruCache<V> {
    capacity: usize,
    order: VecDeque<i64>,
    entries: HashMap<i64, V>,
    gone_ids: HashSet<i64>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl<V> ThumbnailLruCache<V> {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            order: VecDeque::with_capacity(cap + 1),
            entries: HashMap::with_capacity(cap + 1),
            gone_ids: HashSet::new(),
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, thumbnail_id: i64) -> bool {
        self.entries.contains_key(&thumbnail_id)
    }

    pub fn is_gone(&self, thumbnail_id: i64) -> bool {
        self.gone_ids.contains(&thumbnail_id)
    }

    pub fn mark_gone(&mut self, thumbnail_id: i64) -> Option<V> {
        self.gone_ids.insert(thumbnail_id);
        self.remove(thumbnail_id)
    }

    /// Consulta e promove `thumbnail_id` para MRU (mais recentemente usado).
    pub fn get(&mut self, thumbnail_id: i64) -> Option<&V> {
        if self.entries.contains_key(&thumbnail_id) {
            self.promote_mru(thumbnail_id);
            self.hits = self.hits.saturating_add(1);
            self.entries.get(&thumbnail_id)
        } else {
            self.misses = self.misses.saturating_add(1);
            None
        }
    }

    /// Consulta sem alterar a ordem LRU (útil para inspeção/renderização passiva).
    pub fn peek(&self, thumbnail_id: i64) -> Option<&V> {
        self.entries.get(&thumbnail_id)
    }

    /// Insere ou substitui `thumbnail_id` como MRU, aplicando evicção estrita quando `len > capacity`.
    /// Retorna os pares `(id, valor)` despejados para liberação imediata de recursos na GPU.
    pub fn insert(&mut self, thumbnail_id: i64, value: V) -> Vec<(i64, V)> {
        self.gone_ids.remove(&thumbnail_id);
        let mut evicted = Vec::new();
        if let Some(old) = self.entries.insert(thumbnail_id, value) {
            self.promote_mru(thumbnail_id);
            evicted.push((thumbnail_id, old));
        } else {
            self.order.push_back(thumbnail_id);
        }

        while self.entries.len() > self.capacity {
            if let Some(oldest_id) = self.order.pop_front() {
                if let Some(val) = self.entries.remove(&oldest_id) {
                    self.evictions = self.evictions.saturating_add(1);
                    evicted.push((oldest_id, val));
                }
            } else {
                break;
            }
        }
        evicted
    }

    pub fn remove(&mut self, thumbnail_id: i64) -> Option<V> {
        let removed = self.entries.remove(&thumbnail_id);
        if removed.is_some() {
            if let Some(pos) = self.order.iter().position(|&id| id == thumbnail_id) {
                self.order.remove(pos);
            }
            self.evictions = self.evictions.saturating_add(1);
        }
        removed
    }

    /// Libera todas as entradas fora da viewport/janela ativa (`active_ids`).
    pub fn retain_window(&mut self, active_ids: &HashSet<i64>) -> Vec<(i64, V)> {
        let to_evict: Vec<i64> = self
            .order
            .iter()
            .copied()
            .filter(|id| !active_ids.contains(id))
            .collect();
        let mut evicted = Vec::with_capacity(to_evict.len());
        for id in to_evict {
            if let Some(val) = self.remove(id) {
                evicted.push((id, val));
            }
        }
        self.gone_ids.retain(|id| active_ids.contains(id));
        evicted
    }

    /// Esvazia completamente o cache, devolvendo todos os valores para liberação imediata.
    pub fn clear(&mut self) -> Vec<(i64, V)> {
        let mut evicted = Vec::with_capacity(self.entries.len());
        while let Some(id) = self.order.pop_front() {
            if let Some(val) = self.entries.remove(&id) {
                self.evictions = self.evictions.saturating_add(1);
                evicted.push((id, val));
            }
        }
        self.entries.clear();
        self.gone_ids.clear();
        evicted
    }

    /// Ordem atual do mais antigo (LRU) ao mais recente (MRU).
    pub fn lru_to_mru_ids(&self) -> Vec<i64> {
        self.order.iter().copied().collect()
    }

    pub fn stats(&self) -> ThumbnailCacheStats {
        ThumbnailCacheStats {
            capacity: self.capacity,
            len: self.entries.len(),
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            gone_entries: self.gone_ids.len(),
        }
    }

    fn promote_mru(&mut self, thumbnail_id: i64) {
        if let Some(pos) = self.order.iter().position(|&id| id == thumbnail_id) {
            self.order.remove(pos);
        }
        self.order.push_back(thumbnail_id);
    }
}

/// Imagem RGBA decodificada fora da thread da UI (`egui`), pronta para upload em textura GPU.
#[derive(Debug, Clone)]
pub struct DecodedThumbnailRgba {
    pub thumbnail_id: i64,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

struct DecodeJob {
    thumbnail_id: i64,
    generation: u64,
    jpeg_bytes: Vec<u8>,
}

/// Decodificador assíncrono de JPEGs em thread dedicada (nunca bloqueia a thread da UI `egui`),
/// com cancelamento por geração para descartar pedidos antigos ao navegar/dar zoom na timeline.
pub struct AsyncThumbnailDecoder {
    job_tx: Option<Sender<DecodeJob>>,
    result_rx: Receiver<DecodedThumbnailRgba>,
    active_generation: Arc<AtomicU64>,
    decoded_count: Arc<AtomicU64>,
    skipped_stale_count: Arc<AtomicU64>,
    decode_error_count: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl AsyncThumbnailDecoder {
    pub fn spawn(queue_capacity: usize) -> Result<Self, String> {
        let cap = queue_capacity.max(1);
        let (job_tx, job_rx) = bounded::<DecodeJob>(cap);
        let (result_tx, result_rx) = bounded::<DecodedThumbnailRgba>(cap.saturating_mul(2).max(16));
        let active_generation = Arc::new(AtomicU64::new(1));
        let decoded_count = Arc::new(AtomicU64::new(0));
        let skipped_stale_count = Arc::new(AtomicU64::new(0));
        let decode_error_count = Arc::new(AtomicU64::new(0));

        let gen_worker = Arc::clone(&active_generation);
        let dec_worker = Arc::clone(&decoded_count);
        let stale_worker = Arc::clone(&skipped_stale_count);
        let err_worker = Arc::clone(&decode_error_count);

        let handle = thread::Builder::new()
            .name("izanagi-thumb-dec".to_string())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let current_gen = gen_worker.load(Ordering::Acquire);
                    if job.generation < current_gen {
                        stale_worker.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    match image::load_from_memory_with_format(
                        &job.jpeg_bytes,
                        image::ImageFormat::Jpeg,
                    ) {
                        Ok(img) => {
                            let rgba_img = img.to_rgba8();
                            let (width, height) = rgba_img.dimensions();
                            // Verifica novamente se o viewport não mudou durante o decode.
                            if job.generation < gen_worker.load(Ordering::Acquire) {
                                stale_worker.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            dec_worker.fetch_add(1, Ordering::Relaxed);
                            let _ = result_tx.try_send(DecodedThumbnailRgba {
                                thumbnail_id: job.thumbnail_id,
                                generation: job.generation,
                                width,
                                height,
                                rgba: rgba_img.into_raw(),
                            });
                        }
                        Err(_) => {
                            err_worker.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })
            .map_err(|e| format!("falha ao criar thread de decodificação JPEG: {e}"))?;

        Ok(Self {
            job_tx: Some(job_tx),
            result_rx,
            active_generation,
            decoded_count,
            skipped_stale_count,
            decode_error_count,
            handle: Some(handle),
        })
    }

    pub fn current_generation(&self) -> u64 {
        self.active_generation.load(Ordering::Acquire)
    }

    /// Cancela pedidos antigos pendentes avançando a geração ativa (ex.: mudança de viewport/zoom).
    pub fn cancel_stale_requests(&self) -> u64 {
        self.active_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Enfileira bytes JPEG sem bloquear a thread da UI (`try_send`).
    pub fn try_submit_jpeg(&self, thumbnail_id: i64, jpeg_bytes: Vec<u8>) -> bool {
        let Some(tx) = self.job_tx.as_ref() else {
            return false;
        };
        let generation = self.current_generation();
        matches!(
            tx.try_send(DecodeJob {
                thumbnail_id,
                generation,
                jpeg_bytes,
            }),
            Ok(())
        )
    }

    /// Decodifica Base64 recebido do `PreviewBatch` e submete ao worker assíncrono sem bloquear.
    pub fn try_submit_base64(&self, thumbnail_id: i64, jpeg_base64: &str) -> bool {
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(jpeg_base64) else {
            return false;
        };
        self.try_submit_jpeg(thumbnail_id, bytes)
    }

    /// Drena até `max_items` imagens RGBA já decodificadas pertencentes à geração atual.
    pub fn poll_decoded(&self, max_items: usize) -> Vec<DecodedThumbnailRgba> {
        let current_gen = self.current_generation();
        let mut out = Vec::new();
        while out.len() < max_items {
            match self.result_rx.try_recv() {
                Ok(item) => {
                    if item.generation >= current_gen {
                        out.push(item);
                    } else {
                        self.skipped_stale_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(_) => break,
            }
        }
        out
    }

    pub fn decoded_count(&self) -> u64 {
        self.decoded_count.load(Ordering::Relaxed)
    }

    pub fn skipped_stale_count(&self) -> u64 {
        self.skipped_stale_count.load(Ordering::Relaxed)
    }

    pub fn decode_error_count(&self) -> u64 {
        self.decode_error_count.load(Ordering::Relaxed)
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.job_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AsyncThumbnailDecoder {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Textura de miniatura carregada na GPU (`egui::TextureHandle` liberado automaticamente no `Drop`).
pub struct CachedGpuTexture {
    pub texture: egui::TextureHandle,
    pub width: u32,
    pub height: u32,
}

/// Gerenciador integrado de pré-visualização da UI:
/// - Decodifica JPEGs fora da thread `egui` (`AsyncThumbnailDecoder`).
/// - Mantém cache LRU estrito na GPU (máx. 128 texturas).
/// - Libera texturas fora da viewport/janela ativa e suspende trabalho quando minimizada.
pub struct PreviewTextureManager {
    cache: ThumbnailLruCache<CachedGpuTexture>,
    decoder: Option<AsyncThumbnailDecoder>,
    in_flight: HashSet<i64>,
    active_window_ids: HashSet<i64>,
}

impl PreviewTextureManager {
    pub fn new(capacity: usize) -> Self {
        let decoder = AsyncThumbnailDecoder::spawn(DEFAULT_DECODE_QUEUE_CAPACITY).ok();
        Self {
            cache: ThumbnailLruCache::new(capacity),
            decoder,
            in_flight: HashSet::new(),
            active_window_ids: HashSet::new(),
        }
    }

    pub fn stats(&self) -> ThumbnailCacheStats {
        self.cache.stats()
    }

    pub fn get_texture(&mut self, thumbnail_id: i64) -> Option<&CachedGpuTexture> {
        self.cache.get(thumbnail_id)
    }

    pub fn is_gone(&self, thumbnail_id: i64) -> bool {
        self.cache.is_gone(thumbnail_id)
    }

    /// Atualiza o conjunto de miniaturas visíveis na viewport/janela ativa:
    /// libera imediatamente texturas GPU fora dessa janela e retorna os IDs faltantes para `PreviewBatch`.
    pub fn sync_viewport_and_collect_missing(
        &mut self,
        visible_descriptors: &[ThumbnailDescriptor],
        repaints_suspended: bool,
        max_batch_ids: usize,
    ) -> Vec<i64> {
        if repaints_suspended {
            return Vec::new();
        }

        let new_window: HashSet<i64> = visible_descriptors.iter().map(|d| d.thumbnail_id).collect();
        if new_window != self.active_window_ids {
            let _evicted = self.cache.retain_window(&new_window);
            self.in_flight.retain(|id| new_window.contains(id));
            if let Some(dec) = &self.decoder {
                dec.cancel_stale_requests();
            }
            self.active_window_ids = new_window;
        }

        let mut missing = Vec::new();
        for desc in visible_descriptors {
            if missing.len() >= max_batch_ids {
                break;
            }
            let id = desc.thumbnail_id;
            if !self.cache.contains(id)
                && !self.cache.is_gone(id)
                && !self.in_flight.contains(&id)
            {
                missing.push(id);
                self.in_flight.insert(id);
            }
        }
        missing
    }

    /// Entrega itens recebidos de `PreviewBatch` ao decodificador assíncrono (ou marca `Gone`).
    pub fn ingest_preview_batch(&mut self, items: &[PreviewBatchItem]) {
        for item in items {
            match item {
                PreviewBatchItem::Ready {
                    thumbnail_id,
                    jpeg_base64,
                    ..
                } => {
                    let submitted = self
                        .decoder
                        .as_ref()
                        .is_some_and(|d| d.try_submit_base64(*thumbnail_id, jpeg_base64));
                    if !submitted {
                        self.in_flight.remove(thumbnail_id);
                    }
                }
                PreviewBatchItem::Gone { thumbnail_id } => {
                    self.in_flight.remove(thumbnail_id);
                    let _ = self.cache.mark_gone(*thumbnail_id);
                }
            }
        }
    }

    /// Sobe até `max_uploads_per_frame` imagens já decodificadas para texturas GPU do `egui`.
    /// Quando `repaints_suspended == true` (janela minimizada), não consome nem cria texturas.
    pub fn pump_decoded_into_egui(
        &mut self,
        ctx: &egui::Context,
        max_uploads_per_frame: usize,
        repaints_suspended: bool,
    ) -> usize {
        if repaints_suspended {
            return 0;
        }
        let Some(dec) = self.decoder.as_ref() else {
            return 0;
        };

        let ready = dec.poll_decoded(max_uploads_per_frame);
        let mut uploaded = 0usize;
        for decoded in ready {
            self.in_flight.remove(&decoded.thumbnail_id);
            if !self.active_window_ids.is_empty()
                && !self.active_window_ids.contains(&decoded.thumbnail_id)
            {
                continue;
            }
            let color_image = egui::ColorImage::from_rgba_unmultiplied(
                [decoded.width as usize, decoded.height as usize],
                &decoded.rgba,
            );
            let texture = ctx.load_texture(
                format!("izanagi-thumb-{}", decoded.thumbnail_id),
                color_image,
                egui::TextureOptions::LINEAR,
            );
            let _evicted = self.cache.insert(
                decoded.thumbnail_id,
                CachedGpuTexture {
                    texture,
                    width: decoded.width,
                    height: decoded.height,
                },
            );
            uploaded += 1;
        }
        uploaded
    }

    /// Cancela requisições em voo/enfileiradas durante arraste rápido de pan na timeline,
    /// preservando as texturas já carregadas em cache na GPU.
    pub fn cancel_stale_in_flight(&mut self) {
        if let Some(dec) = &self.decoder {
            dec.cancel_stale_requests();
        }
        self.in_flight.clear();
    }

    /// Cancela leituras/decodificações e libera todas as texturas na GPU (ex.: `WM_CLOSE`).
    pub fn clear_all(&mut self) {
        if let Some(dec) = &self.decoder {
            dec.cancel_stale_requests();
        }
        self.in_flight.clear();
        self.active_window_ids.clear();
        let _ = self.cache.clear();
    }
}

/// Resultado da busca da miniatura mais próxima do cursor para Hover Frame Preview (seção 10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearestThumbnailMatch {
    pub descriptor: ThumbnailDescriptor,
    /// Distância com sinal `cursor_ms - descriptor.timestamp_ms` em milissegundos.
    pub signed_delta_ms: i64,
    pub abs_delta_ms: u64,
}

/// Encontra a miniatura 160×90 mais próxima de `cursor_ms` (mostrando horário real e distância do cursor).
pub fn find_nearest_thumbnail(
    descriptors: &[ThumbnailDescriptor],
    cursor_ms: u64,
) -> Option<NearestThumbnailMatch> {
    let mut best: Option<NearestThumbnailMatch> = None;
    for desc in descriptors {
        let signed = (cursor_ms as i128 - desc.timestamp_ms as i128)
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        let abs = cursor_ms.abs_diff(desc.timestamp_ms);
        let is_better = match &best {
            None => true,
            Some(prev) => abs < prev.abs_delta_ms,
        };
        if is_better {
            best = Some(NearestThumbnailMatch {
                descriptor: desc.clone(),
                signed_delta_ms: signed,
                abs_delta_ms: abs,
            });
        }
    }
    best
}

/// Encontra a miniatura mais próxima de `cursor_ms` somente se estiver dentro de `max_distance_ms`.
/// Evita repetir uma miniatura distante (ex.: de `00:30`) em tiles de `18:00` quando o trecho
/// ainda está sendo carregado ou não possui miniatura próxima.
pub fn find_nearest_thumbnail_within(
    descriptors: &[ThumbnailDescriptor],
    cursor_ms: u64,
    max_distance_ms: u64,
) -> Option<NearestThumbnailMatch> {
    find_nearest_thumbnail(descriptors, cursor_ms).filter(|m| m.abs_delta_ms <= max_distance_ms)
}

/// Seleciona uniformemente 1 descritor de miniatura por tile visível dentro de `[vis_from_ms, vis_to_ms]`,
/// deduplicando por `thumbnail_id` em ordem visual. Garante distribuição homogênea ao longo de toda
/// a sessão (mesmo em gravações de 20+ minutos), evitando concentrar o batch apenas nos primeiros 30 s.
pub fn sample_tile_thumbnail_descriptors(
    descriptors: &[ThumbnailDescriptor],
    vis_from_ms: u64,
    vis_to_ms: u64,
    tile_count: usize,
    max_distance_ms: u64,
) -> Vec<ThumbnailDescriptor> {
    if descriptors.is_empty() || vis_to_ms <= vis_from_ms {
        return Vec::new();
    }
    let count = tile_count.clamp(1, 64);
    let span = vis_to_ms.saturating_sub(vis_from_ms).max(1);
    let mut seen = HashSet::with_capacity(count);
    let mut sampled = Vec::with_capacity(count);
    for idx in 0..count {
        let offset = ((idx as u128 * 2 + 1) * span as u128) / (count as u128 * 2);
        let center_ms = vis_from_ms.saturating_add(offset as u64);
        if let Some(nearest) = find_nearest_thumbnail_within(descriptors, center_ms, max_distance_ms)
        {
            if seen.insert(nearest.descriptor.thumbnail_id) {
                sampled.push(nearest.descriptor);
            }
        }
    }
    sampled
}
