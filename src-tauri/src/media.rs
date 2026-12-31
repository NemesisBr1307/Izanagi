use izanagi_core::engine::MediaReader;
use izanagi_core::media::projection::{
    project_fragment_single_track_bytes, project_init_segment_single_track,
    FragmentProjectionOutcome, FragmentValidationContext, ProjectedTrackKind,
    MAX_INIT_SEGMENT_BYTES,
};
use izanagi_core::media::hex_to_32_bytes;
use izanagi_core::store::index::{SegmentDbState, StoreError, StoreIndex};
use izanagi_core::store::writer::{ManagedBufferRoot, MAX_FRAGMENT_BYTES};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

/// Nome do esquema customizado local de entrega de mídia (Spec §5.2).
pub const MEDIA_SCHEME_NAME: &str = "izanagi-media";
/// Origem de produção exata do Tauri v2 no Windows/WebView2.
pub const PROD_WEBVIEW_ORIGIN: &str = "http://tauri.localhost";
/// Origem de desenvolvimento permitida apenas em builds `debug_assertions`.
pub const DEV_WEBVIEW_ORIGIN: &str = "http://127.0.0.1:5173";
/// Número fixo de workers dedicados com conexão SQLite RO persistente.
pub const MEDIA_POOL_WORKERS: usize = 4;
/// Capacidade máxima da fila limitada de requisições do protocolo `izanagi-media`.
pub const MEDIA_POOL_QUEUE_CAPACITY: usize = 32;
/// Limite defensivo de tamanho para uma miniatura JPEG 320x180 (512 KiB).
pub const MAX_THUMBNAIL_BYTES: u64 = 512 * 1024;

/// Rota válida do protocolo `izanagi-media://`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRoute {
    VideoInit {
        generation: u64,
        session_id: i64,
    },
    AudioInit {
        generation: u64,
        session_id: i64,
    },
    VideoSegment {
        generation: u64,
        session_id: i64,
        segment_id: i64,
    },
    AudioSegment {
        generation: u64,
        session_id: i64,
        segment_id: i64,
    },
    Thumbnail {
        generation: u64,
        session_id: i64,
        thumbnail_id: i64,
    },
}

impl MediaRoute {
    pub const fn generation(self) -> u64 {
        match self {
            Self::VideoInit { generation, .. }
            | Self::AudioInit { generation, .. }
            | Self::VideoSegment { generation, .. }
            | Self::AudioSegment { generation, .. }
            | Self::Thumbnail { generation, .. } => generation,
        }
    }

    pub const fn session_id(self) -> i64 {
        match self {
            Self::VideoInit { session_id, .. }
            | Self::AudioInit { session_id, .. }
            | Self::VideoSegment { session_id, .. }
            | Self::AudioSegment { session_id, .. }
            | Self::Thumbnail { session_id, .. } => session_id,
        }
    }
}

/// Representação independente de requisição HTTP do protocolo `izanagi-media`,
/// permitindo testes unitários e de integração completos sem depender do WebView2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaHttpRequest {
    pub webview_label: String,
    pub method: String,
    pub uri: String,
    pub origin: Option<String>,
    pub access_control_request_method: Option<String>,
    pub access_control_request_headers: Option<String>,
}

/// Representação de resposta HTTP gerada pelo protocolo `izanagi-media`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl MediaHttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn into_tauri_response(self) -> tauri::http::Response<Vec<u8>> {
        let mut builder = tauri::http::Response::builder().status(self.status);
        for (name, value) in &self.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        builder.body(self.body).unwrap_or_else(|_| {
            tauri::http::Response::builder()
                .status(500)
                .header("Cache-Control", "no-store")
                .header("X-Content-Type-Options", "nosniff")
                .body(Vec::new())
                .expect("resposta HTTP 500 de fallback válida")
        })
    }
}

/// Valida o cabeçalho `Origin` com correspondência exata (nunca wildcard `*`).
pub fn validate_origin(origin: Option<&str>, allow_dev_origin: bool) -> Option<&str> {
    let raw = origin?.trim();
    if raw == PROD_WEBVIEW_ORIGIN {
        return Some(PROD_WEBVIEW_ORIGIN);
    }
    if allow_dev_origin && raw == DEV_WEBVIEW_ORIGIN {
        return Some(DEV_WEBVIEW_ORIGIN);
    }
    None
}

/// Extrai e valida esquema + host + caminho bruto de uma URI do protocolo `izanagi-media`.
/// Rejeita traversal simples ou codificado (`..`, `%`, `\`, `\0`, `:`, `?`, `#`, `//`).
pub fn extract_and_parse_route_from_uri(uri: &str) -> Result<MediaRoute, (u16, &'static str)> {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        return Err((400, "invalid request uri"));
    }

    let raw_path = if let Some(rest) = trimmed.strip_prefix("http://") {
        let Some((authority, path)) = split_authority_and_path(rest) else {
            return Err((400, "invalid media route"));
        };
        if !authority.eq_ignore_ascii_case("izanagi-media.localhost") {
            return Err((403, "forbidden media host"));
        }
        path
    } else if let Some(rest) = trimmed.strip_prefix("izanagi-media://") {
        let Some((authority, path)) = split_authority_and_path(rest) else {
            return Err((400, "invalid media route"));
        };
        if !authority.eq_ignore_ascii_case("localhost")
            && !authority.eq_ignore_ascii_case("izanagi-media.localhost")
        {
            return Err((403, "forbidden media host"));
        }
        path
    } else if trimmed.starts_with('/') {
        trimmed
    } else {
        return Err((403, "forbidden media scheme"));
    };

    parse_media_route(raw_path).ok_or((400, "invalid media route"))
}

fn split_authority_and_path(rest: &str) -> Option<(&str, &str)> {
    let slash_idx = rest.find('/')?;
    let authority = &rest[..slash_idx];
    let path = &rest[slash_idx..];
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return None;
    }
    Some((authority, path))
}

/// Parser estrito das 5 rotas aceitas pelo protocolo `izanagi-media`.
/// Rejeita qualquer traversal, escape percentual, barra invertida, query string ou ID não decimal positivo.
pub fn parse_media_route(raw_path: &str) -> Option<MediaRoute> {
    if !raw_path.starts_with('/') || raw_path.len() > 256 {
        return None;
    }
    if raw_path.bytes().any(|b| {
        matches!(b, b'\\' | b'%' | b'?' | b'#' | b':' | b'\0' | b' ')
            || b <= 0x1F
            || b >= 0x7F
    }) {
        return None;
    }
    if raw_path.contains("//") || raw_path.contains("..") {
        return None;
    }

    let mut parts = raw_path[1..].split('/');
    let version = parts.next()?;
    let gen_str = parts.next()?;
    let session_str = parts.next()?;
    let category = parts.next()?;
    let leaf = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    if version != "v1" {
        return None;
    }
    let generation = parse_strict_u64(gen_str)?;
    let session_id = parse_strict_positive_i64(session_str)?;

    match category {
        "video" => {
            if leaf == "init.mp4" {
                Some(MediaRoute::VideoInit {
                    generation,
                    session_id,
                })
            } else {
                let stem = leaf.strip_suffix(".m4s")?;
                let segment_id = parse_strict_positive_i64(stem)?;
                Some(MediaRoute::VideoSegment {
                    generation,
                    session_id,
                    segment_id,
                })
            }
        }
        "audio" => {
            if leaf == "init.mp4" {
                Some(MediaRoute::AudioInit {
                    generation,
                    session_id,
                })
            } else {
                let stem = leaf.strip_suffix(".m4s")?;
                let segment_id = parse_strict_positive_i64(stem)?;
                Some(MediaRoute::AudioSegment {
                    generation,
                    session_id,
                    segment_id,
                })
            }
        }
        "thumbs" => {
            let stem = leaf.strip_suffix(".jpg")?;
            let thumbnail_id = parse_strict_positive_i64(stem)?;
            Some(MediaRoute::Thumbnail {
                generation,
                session_id,
                thumbnail_id,
            })
        }
        _ => None,
    }
}

fn parse_strict_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || raw.len() > 20 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn parse_strict_positive_i64(raw: &str) -> Option<i64> {
    if raw.is_empty() || raw.len() > 19 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let val = raw.parse::<i64>().ok()?;
    (val > 0).then_some(val)
}

fn validate_preflight(
    req_method: Option<&str>,
    req_headers: Option<&str>,
) -> Result<(), &'static str> {
    let method = req_method.map(str::trim).unwrap_or("");
    if method != "GET" {
        return Err("preflight method not allowed");
    }
    if let Some(raw_headers) = req_headers {
        for part in raw_headers.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            if !token.eq_ignore_ascii_case("accept")
                && !token.eq_ignore_ascii_case("content-type")
            {
                return Err("preflight header not allowed");
            }
        }
    }
    Ok(())
}

fn build_response(
    status: u16,
    content_type: Option<&str>,
    origin: Option<&str>,
    is_preflight: bool,
    body: Vec<u8>,
) -> MediaHttpResponse {
    let mut headers = Vec::with_capacity(8);
    headers.push(("Cache-Control".to_string(), "no-store".to_string()));
    headers.push(("X-Content-Type-Options".to_string(), "nosniff".to_string()));
    headers.push(("Content-Length".to_string(), body.len().to_string()));
    if let Some(ct) = content_type {
        headers.push(("Content-Type".to_string(), ct.to_string()));
    }
    if let Some(allowed_origin) = origin {
        headers.push((
            "Access-Control-Allow-Origin".to_string(),
            allowed_origin.to_string(),
        ));
        if is_preflight {
            headers.push((
                "Access-Control-Allow-Methods".to_string(),
                "GET, OPTIONS".to_string(),
            ));
            headers.push((
                "Access-Control-Allow-Headers".to_string(),
                "Accept, Content-Type".to_string(),
            ));
            headers.push((
                "Vary".to_string(),
                "Origin, Access-Control-Request-Method, Access-Control-Request-Headers"
                    .to_string(),
            ));
        } else {
            headers.push(("Vary".to_string(), "Origin".to_string()));
        }
    }
    MediaHttpResponse {
        status,
        headers,
        body,
    }
}

fn build_error_response(status: u16, message: &str, origin: Option<&str>) -> MediaHttpResponse {
    build_response(
        status,
        Some("text/plain; charset=utf-8"),
        origin,
        false,
        message.as_bytes().to_vec(),
    )
}

struct MediaJob {
    route: MediaRoute,
    origin: String,
    respond: Box<dyn FnOnce(MediaHttpResponse) + Send>,
}

type SegmentCell = std::sync::OnceLock<Result<Vec<u8>, (u16, &'static str)>>;
type SegmentKey = (i64, i64, u64);
#[derive(Default)]
struct SegmentCache {
    binding: Option<(u64, String)>,
    // A reserva inclui leituras em andamento. O mutex nunca protege E/S.
    entries: Vec<(SegmentKey, Arc<SegmentCell>)>,
    active: Vec<(SegmentKey, std::sync::Weak<SegmentCell>)>,
}
impl SegmentCache {
    fn bind(&mut self, binding: (u64, String)) {
        if self.binding.as_ref() != Some(&binding) {
            self.entries.clear();
            self.active.clear();
            self.binding = Some(binding);
        }
    }
    fn reserve(&mut self, binding: (u64, String), key: SegmentKey) -> Arc<SegmentCell> {
        self.bind(binding);
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            let entry = self.entries.remove(pos);
            let cell = entry.1.clone();
            self.entries.push(entry);
            return cell;
        }
        // Uma leitura em andamento pode ter saído da LRU ou ser maior que o teto.
        // A referência fraca não mantém os dados vivos após a última projeção.
        self.active
            .retain(|(_, pending)| pending.strong_count() > 0);
        if let Some(cell) = self
            .active
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, p)| p.upgrade())
        {
            return cell;
        }
        let cell = Arc::new(SegmentCell::new());
        self.active.push((key, Arc::downgrade(&cell)));
        const LIMIT: u64 = 24 * 1024 * 1024;
        if key.2 <= LIMIT {
            while self.entries.len() >= 4
                || self.entries.iter().map(|(k, _)| k.2).sum::<u64>() + key.2 > LIMIT
            {
                self.entries.remove(0);
            }
            self.entries.push((key, cell.clone()));
        }
        cell
    }
}

#[test]
fn shared_reads_lru_and_generation() {
    let mut cache = SegmentCache::default();
    let get = |c: &mut SegmentCache, id, size| c.reserve((1, "root".into()), (1, id, size));
    let first = get(&mut cache, 1, 10);
    let other = Arc::downgrade(&get(&mut cache, 2, 10));
    get(&mut cache, 3, 10);
    get(&mut cache, 4, 10);
    assert!(Arc::ptr_eq(&first, &get(&mut cache, 1, 10)));
    get(&mut cache, 5, 10);
    assert!(other.upgrade().is_none());
    get(&mut cache, 6, 24 * 1024 * 1024);
    assert_eq!(cache.entries.len(), 1);
    let oversized = get(&mut cache, 7, 25 * 1024 * 1024);
    assert!(Arc::ptr_eq(
        &oversized,
        &get(&mut cache, 7, 25 * 1024 * 1024)
    ));
    assert_eq!(cache.entries.len(), 1);
    let old = get(&mut cache, 1, 10);
    assert!(!Arc::ptr_eq(
        &old,
        &cache.reserve((2, "root".into()), (1, 1, 10))
    ));
}

#[test]
fn concurrent_audio_video_read_once() {
    let cache = Mutex::new(SegmentCache::default());
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let barrier = std::sync::Barrier::new(2);
    thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                let cell = cache.lock().unwrap().reserve((1, "root".into()), (1, 1, 3));
                barrier.wait();
                let bytes = cell.get_or_init(|| {
                    reads.fetch_add(1, Ordering::Relaxed);
                    Ok(vec![1, 2, 3])
                });
                assert_eq!(bytes.as_ref().unwrap(), &[1, 2, 3]);
            });
        }
    });
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

struct WorkerConnection {
    generation: u64,
    db_path: PathBuf,
    index: StoreIndex,
}

type BeforeReadHook = Arc<dyn Fn(MediaRoute) + Send + Sync>;

/// Pool dedicado de 4 threads com conexão SQLite RO persistente por worker e fila limitada (32).
/// Opera completamente fora do ator de captura, do mixer, do encoder e do worker de exportação.
pub struct MediaReadPool {
    allow_dev_origin: bool,
    shutting_down: Arc<AtomicBool>,
    tx: Mutex<Option<SyncSender<MediaJob>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl MediaReadPool {
    pub fn start(media_reader: MediaReader) -> Result<Arc<Self>, String> {
        Self::start_with_options(media_reader, cfg!(debug_assertions), None)
    }

    pub fn start_with_options(
        media_reader: MediaReader,
        allow_dev_origin: bool,
        before_read_hook: Option<BeforeReadHook>,
    ) -> Result<Arc<Self>, String> {
        let (tx, rx) = mpsc::sync_channel::<MediaJob>(MEDIA_POOL_QUEUE_CAPACITY);
        let shared_rx: Arc<Mutex<Receiver<MediaJob>>> = Arc::new(Mutex::new(rx));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::with_capacity(MEDIA_POOL_WORKERS);

        let cache = Arc::new(Mutex::new(SegmentCache::default()));
        for idx in 0..MEDIA_POOL_WORKERS {
            let cache = cache.clone();
            let worker_rx = Arc::clone(&shared_rx);
            let worker_reader = media_reader.clone();
            let worker_shutdown = Arc::clone(&shutting_down);
            let worker_hook = before_read_hook.clone();
            let handle = thread::Builder::new()
                .name(format!("izanagi-media-ro-{idx}"))
                .spawn(move || {
                    let mut cached_conn: Option<WorkerConnection> = None;
                    loop {
                        let job = {
                            let Ok(guard) = worker_rx.lock() else {
                                break;
                            };
                            match guard.recv() {
                                Ok(job) => job,
                                Err(_) => break,
                            }
                        };

                        if worker_shutdown.load(Ordering::Acquire) {
                            (job.respond)(build_error_response(
                                503,
                                "media service shutting down",
                                Some(&job.origin),
                            ));
                            continue;
                        }

                        let response = execute_media_get(
                            &cache,
                            &worker_reader,
                            &mut cached_conn,
                            job.route,
                            &job.origin,
                            worker_hook.as_deref(),
                        );
                        if response.status == 410 {
                            *cache.lock().unwrap() = SegmentCache::default();
                        }
                        (job.respond)(response);
                    }
                })
                .map_err(|e| format!("falha ao iniciar worker RO de mídia #{idx}: {e}"))?;
            workers.push(handle);
        }

        Ok(Arc::new(Self {
            allow_dev_origin,
            shutting_down,
            tx: Mutex::new(Some(tx)),
            workers: Mutex::new(workers),
        }))
    }

    /// Marca encerramento, fecha o canal de entrada e aguarda os 4 workers drenarem/encerrarem.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        if let Ok(mut guard) = self.tx.lock() {
            guard.take();
        }
        if let Ok(mut handles) = self.workers.lock() {
            for handle in handles.drain(..) {
                let _ = handle.join();
            }
        }
    }

    /// Submete uma requisição do protocolo `izanagi-media` de forma assíncrona (não bloqueante).
    pub fn dispatch_async<F>(&self, req: MediaHttpRequest, respond: F)
    where
        F: FnOnce(MediaHttpResponse) + Send + 'static,
    {
        if req.webview_label != "main" {
            respond(build_error_response(403, "forbidden webview", None));
            return;
        }

        let Some(allowed_origin) =
            validate_origin(req.origin.as_deref(), self.allow_dev_origin).map(str::to_string)
        else {
            respond(build_error_response(403, "forbidden origin", None));
            return;
        };

        let route = match extract_and_parse_route_from_uri(&req.uri) {
            Ok(route) => route,
            Err((status, msg)) => {
                respond(build_error_response(status, msg, Some(&allowed_origin)));
                return;
            }
        };

        match req.method.as_str() {
            "OPTIONS" => {
                if let Err(msg) = validate_preflight(
                    req.access_control_request_method.as_deref(),
                    req.access_control_request_headers.as_deref(),
                ) {
                    respond(build_error_response(403, msg, Some(&allowed_origin)));
                    return;
                }
                // Preflight válido: 204 imediato sem abrir SQLite ou disco.
                respond(build_response(
                    204,
                    None,
                    Some(&allowed_origin),
                    true,
                    Vec::new(),
                ));
            }
            "GET" => {
                if self.shutting_down.load(Ordering::Acquire) {
                    respond(build_error_response(
                        503,
                        "media service shutting down",
                        Some(&allowed_origin),
                    ));
                    return;
                }

                let job = MediaJob {
                    route,
                    origin: allowed_origin.clone(),
                    respond: Box::new(respond),
                };

                let tx_opt = self.tx.lock().ok().and_then(|g| g.clone());
                let Some(tx) = tx_opt else {
                    (job.respond)(build_error_response(
                        503,
                        "media service unavailable",
                        Some(&allowed_origin),
                    ));
                    return;
                };

                match tx.try_send(job) {
                    Ok(()) => {}
                    Err(TrySendError::Full(rejected)) => {
                        (rejected.respond)(build_error_response(
                            503,
                            "media read pool saturated",
                            Some(&allowed_origin),
                        ));
                    }
                    Err(TrySendError::Disconnected(rejected)) => {
                        (rejected.respond)(build_error_response(
                            503,
                            "media service unavailable",
                            Some(&allowed_origin),
                        ));
                    }
                }
            }
            _ => {
                respond(build_error_response(
                    405,
                    "method not allowed",
                    Some(&allowed_origin),
                ));
            }
        }
    }

    /// Auxiliar síncrono para testes de integração e verificação direta do pool.
    pub fn handle_blocking(&self, req: MediaHttpRequest) -> MediaHttpResponse {
        let (tx, rx) = mpsc::sync_channel(1);
        self.dispatch_async(req, move |resp| {
            let _ = tx.send(resp);
        });
        rx.recv().unwrap_or_else(|_| {
            build_error_response(500, "media worker dropped response", None)
        })
    }

    /// Adaptador para `tauri::Builder::register_asynchronous_uri_scheme_protocol`.
    pub fn handle_tauri_protocol(
        &self,
        webview_label: &str,
        request: tauri::http::Request<Vec<u8>>,
        responder: tauri::UriSchemeResponder,
    ) {
        let header_str = |name: &str| -> Option<String> {
            request
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };

        let media_req = MediaHttpRequest {
            webview_label: webview_label.to_string(),
            method: request.method().as_str().to_string(),
            uri: request.uri().to_string(),
            origin: header_str("origin"),
            access_control_request_method: header_str("access-control-request-method"),
            access_control_request_headers: header_str("access-control-request-headers"),
        };

        self.dispatch_async(media_req, move |resp| {
            responder.respond(resp.into_tauri_response());
        });
    }
}

impl Drop for MediaReadPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn ensure_worker_connection<'a>(
    cached: &'a mut Option<WorkerConnection>,
    generation: u64,
    db_path: &PathBuf,
) -> Result<&'a StoreIndex, StoreError> {
    let needs_reopen = match cached.as_ref() {
        Some(conn) => conn.generation != generation || &conn.db_path != db_path,
        None => true,
    };
    if needs_reopen {
        *cached = None;
        let index = StoreIndex::open_read_only(db_path)?;
        *cached = Some(WorkerConnection {
            generation,
            db_path: db_path.clone(),
            index,
        });
    }
    Ok(&cached.as_ref().expect("conexão RO inicializada").index)
}

fn execute_media_get(
    cache: &Mutex<SegmentCache>,
    media_reader: &MediaReader,
    cached_conn: &mut Option<WorkerConnection>,
    route: MediaRoute,
    origin: &str,
    before_read_hook: Option<&(dyn Fn(MediaRoute) + Send + Sync)>,
) -> MediaHttpResponse {
    let Ok((current_gen, db_path_opt, root_opt)) = media_reader.binding_snapshot() else {
        return build_error_response(503, "storage binding unavailable", Some(origin));
    };

    if route.generation() != current_gen {
        return build_error_response(410, "storage generation expired", Some(origin));
    }

    let (Some(db_path), Some(root)) = (db_path_opt, root_opt) else {
        return build_error_response(503, "storage not initialized", Some(origin));
    };

    cache.lock().unwrap().bind((current_gen, root.dir_string()));
    let index = match ensure_worker_connection(cached_conn, current_gen, &db_path) {
        Ok(idx) => idx,
        Err(_) => {
            return build_error_response(503, "read-only index unavailable", Some(origin));
        }
    };

    match route {
        MediaRoute::VideoInit { session_id, .. } => serve_init(
            media_reader,
            index,
            &root,
            current_gen,
            session_id,
            ProjectedTrackKind::Video,
            origin,
            before_read_hook,
            route,
        ),
        MediaRoute::AudioInit { session_id, .. } => serve_init(
            media_reader,
            index,
            &root,
            current_gen,
            session_id,
            ProjectedTrackKind::MixAudio,
            origin,
            before_read_hook,
            route,
        ),
        MediaRoute::VideoSegment {
            session_id,
            segment_id,
            ..
        } => serve_segment(
            cache,
            media_reader,
            index,
            &root,
            current_gen,
            session_id,
            segment_id,
            ProjectedTrackKind::Video,
            origin,
            before_read_hook,
            route,
        ),
        MediaRoute::AudioSegment {
            session_id,
            segment_id,
            ..
        } => serve_segment(
            cache,
            media_reader,
            index,
            &root,
            current_gen,
            session_id,
            segment_id,
            ProjectedTrackKind::MixAudio,
            origin,
            before_read_hook,
            route,
        ),
        MediaRoute::Thumbnail {
            session_id,
            thumbnail_id,
            ..
        } => serve_thumbnail(
            media_reader,
            index,
            &root,
            current_gen,
            session_id,
            thumbnail_id,
            origin,
            before_read_hook,
            route,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_init(
    media_reader: &MediaReader,
    index: &StoreIndex,
    root: &ManagedBufferRoot,
    current_gen: u64,
    session_id: i64,
    kind: ProjectedTrackKind,
    origin: &str,
    before_read_hook: Option<&(dyn Fn(MediaRoute) + Send + Sync)>,
    route: MediaRoute,
) -> MediaHttpResponse {
    let session = match index.get_session(session_id) {
        Ok(Some(s)) => s,
        Ok(None) => return build_error_response(404, "session not found", Some(origin)),
        Err(_) => return build_error_response(503, "index query failed", Some(origin)),
    };

    if session.root_path != root.dir_string() {
        return build_error_response(410, "session belongs to previous buffer", Some(origin));
    }

    if let Some(hook) = before_read_hook {
        hook(route);
    }

    let (mut file, actual_len) = match root.open_verified_read_handle(&session.init_path) {
        Ok(pair) => pair,
        Err(StoreError::UnsafePath(_)) => {
            return build_error_response(403, "unsafe media path rejected", Some(origin));
        }
        Err(StoreError::NotFound(_)) => {
            if media_reader.storage_generation() != current_gen {
                return build_error_response(410, "storage generation expired", Some(origin));
            }
            return build_error_response(404, "init segment not found", Some(origin));
        }
        Err(_) => {
            return build_error_response(503, "media handle open failed", Some(origin));
        }
    };

    if actual_len == 0 || actual_len > MAX_INIT_SEGMENT_BYTES as u64 {
        return build_error_response(422, "invalid init segment size", Some(origin));
    }

    let mut raw = vec![0u8; actual_len as usize];
    if file.read_exact(&mut raw).is_err() {
        if media_reader.storage_generation() != current_gen {
            return build_error_response(410, "storage generation expired", Some(origin));
        }
        return build_error_response(422, "failed to read init segment", Some(origin));
    }

    if media_reader.storage_generation() != current_gen {
        return build_error_response(410, "storage generation expired", Some(origin));
    }

    match project_init_segment_single_track(&raw, kind) {
        Ok(projected) => {
            build_response(200, Some(kind.mime_type()), Some(origin), false, projected)
        }
        Err(_) => build_error_response(422, "corrupt init segment", Some(origin)),
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_segment(
    cache: &Mutex<SegmentCache>,
    media_reader: &MediaReader,
    index: &StoreIndex,
    root: &ManagedBufferRoot,
    current_gen: u64,
    session_id: i64,
    segment_id: i64,
    kind: ProjectedTrackKind,
    origin: &str,
    before_read_hook: Option<&(dyn Fn(MediaRoute) + Send + Sync)>,
    route: MediaRoute,
) -> MediaHttpResponse {
    let session = match index.get_session(session_id) {
        Ok(Some(s)) => s,
        Ok(None) => return build_error_response(404, "session not found", Some(origin)),
        Err(_) => return build_error_response(503, "index query failed", Some(origin)),
    };

    let seg = match index.get_segment(segment_id) {
        Ok(Some(s)) if s.session_id == session_id => s,
        Ok(_) => return build_error_response(404, "segment not found", Some(origin)),
        Err(_) => return build_error_response(503, "index query failed", Some(origin)),
    };

    match seg.state {
        SegmentDbState::Ready => {}
        SegmentDbState::Deleting | SegmentDbState::Lost => {
            return build_error_response(410, "segment expired", Some(origin));
        }
        SegmentDbState::Writing => {
            return build_error_response(404, "segment not ready", Some(origin));
        }
    }

    if session.root_path != root.dir_string() {
        return build_error_response(410, "segment belongs to previous buffer", Some(origin));
    }

    if seg.size_bytes == 0 || seg.size_bytes > MAX_FRAGMENT_BYTES {
        return build_error_response(422, "invalid segment size", Some(origin));
    }

    if let Some(hook) = before_read_hook {
        hook(route);
    }

    let cell = cache.lock().unwrap().reserve(
        (current_gen, session.root_path.clone()),
        (session_id, segment_id, seg.size_bytes),
    );
    let bytes = cell.get_or_init(|| {
        let (mut file, len) =
            root.open_verified_read_handle(&seg.rel_path)
                .map_err(|err| match err {
                    StoreError::UnsafePath(_) => (403, "unsafe media path rejected"),
                    StoreError::NotFound(_) => (410, "segment evicted by fifo"),
                    _ => (503, "media handle open failed"),
                })?;
        if len != seg.size_bytes {
            return Err((422, "segment size mismatch"));
        }
        let mut data = vec![0; len as usize];
        file.read_exact(&mut data)
            .map_err(|_| (503, "media read failed"))?;
        Ok(data)
    });
    let bytes = match bytes {
        Ok(b) => b,
        Err(err) => {
            {
                let mut cache = cache.lock().unwrap();
                cache.entries.retain(|(_, c)| !Arc::ptr_eq(c, &cell));
                cache
                    .active
                    .retain(|(_, c)| c.as_ptr() != Arc::as_ptr(&cell));
            }
            if is_segment_gone(media_reader, index, current_gen, segment_id) {
                return build_error_response(410, "segment expired", Some(origin));
            }
            return build_error_response(err.0, err.1, Some(origin));
        }
    };

    let expected_hash = hex_to_32_bytes(&session.config_hash).ok();
    let ctx = FragmentValidationContext {
        expected_session_id: Some(session_id as u64),
        expected_seq: Some(seg.seq),
        expected_config_hash: expected_hash.as_ref(),
        max_bytes: MAX_FRAGMENT_BYTES,
    };

    let outcome = match project_fragment_single_track_bytes(bytes, kind, &ctx) {
        Ok(outcome) => outcome,
        Err(_) => {
            if is_segment_gone(media_reader, index, current_gen, segment_id) {
                return build_error_response(410, "segment expired", Some(origin));
            }
            return build_error_response(422, "corrupt fragment", Some(origin));
        }
    };

    // Revalidação pós-leitura contra corrida de FIFO ou troca de geração.
    if is_segment_gone(media_reader, index, current_gen, segment_id) {
        return build_error_response(410, "segment expired", Some(origin));
    }

    match outcome {
        FragmentProjectionOutcome::Projected(bytes) => {
            build_response(200, Some(kind.mime_type()), Some(origin), false, bytes)
        }
        FragmentProjectionOutcome::TrackAbsent => {
            build_response(204, None, Some(origin), false, Vec::new())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_thumbnail(
    media_reader: &MediaReader,
    index: &StoreIndex,
    root: &ManagedBufferRoot,
    current_gen: u64,
    session_id: i64,
    thumbnail_id: i64,
    origin: &str,
    before_read_hook: Option<&(dyn Fn(MediaRoute) + Send + Sync)>,
    route: MediaRoute,
) -> MediaHttpResponse {
    let (thumb, session_root_path) = match index.get_thumbnail_for_preview(thumbnail_id) {
        Ok(Some(pair)) if pair.0.session_id == session_id => pair,
        Ok(_) => return build_error_response(404, "thumbnail not found", Some(origin)),
        Err(_) => return build_error_response(503, "index query failed", Some(origin)),
    };

    if session_root_path != root.dir_string() {
        return build_error_response(410, "thumbnail belongs to previous buffer", Some(origin));
    }

    if thumb.size_bytes == 0 || thumb.size_bytes > MAX_THUMBNAIL_BYTES {
        return build_error_response(422, "invalid thumbnail size", Some(origin));
    }

    if let Some(hook) = before_read_hook {
        hook(route);
    }

    let (mut file, actual_len) = match root.open_verified_read_handle(&thumb.rel_path) {
        Ok(pair) => pair,
        Err(StoreError::UnsafePath(_)) => {
            return build_error_response(403, "unsafe media path rejected", Some(origin));
        }
        Err(StoreError::NotFound(_)) => {
            return build_error_response(410, "thumbnail evicted by fifo", Some(origin));
        }
        Err(_) => {
            return build_error_response(503, "thumbnail handle open failed", Some(origin));
        }
    };

    if actual_len == 0 || actual_len > MAX_THUMBNAIL_BYTES || actual_len != thumb.size_bytes {
        if is_thumbnail_gone(media_reader, index, current_gen, thumbnail_id) {
            return build_error_response(410, "thumbnail expired", Some(origin));
        }
        return build_error_response(422, "thumbnail size mismatch", Some(origin));
    }

    let mut bytes = vec![0u8; actual_len as usize];
    if file.read_exact(&mut bytes).is_err() {
        if is_thumbnail_gone(media_reader, index, current_gen, thumbnail_id) {
            return build_error_response(410, "thumbnail expired", Some(origin));
        }
        return build_error_response(422, "failed to read thumbnail", Some(origin));
    }

    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return build_error_response(422, "corrupt jpeg thumbnail", Some(origin));
    }

    if is_thumbnail_gone(media_reader, index, current_gen, thumbnail_id) {
        return build_error_response(410, "thumbnail expired", Some(origin));
    }

    build_response(200, Some("image/jpeg"), Some(origin), false, bytes)
}

fn is_segment_gone(
    media_reader: &MediaReader,
    index: &StoreIndex,
    expected_gen: u64,
    segment_id: i64,
) -> bool {
    if media_reader.storage_generation() != expected_gen {
        return true;
    }
    match index.get_segment(segment_id) {
        Ok(Some(seg)) => seg.state != SegmentDbState::Ready,
        Ok(None) => true,
        Err(_) => false,
    }
}

fn is_thumbnail_gone(
    media_reader: &MediaReader,
    index: &StoreIndex,
    expected_gen: u64,
    thumbnail_id: i64,
) -> bool {
    if media_reader.storage_generation() != expected_gen {
        return true;
    }
    match index.get_thumbnail_for_preview(thumbnail_id) {
        Ok(Some(_)) => false,
        Ok(None) => true,
        Err(_) => false,
    }
}
