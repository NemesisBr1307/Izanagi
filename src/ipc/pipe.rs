use crate::ipc::protocol::{
    decode_frame, encode_frame, IpcCommand, IpcEnvelope, IpcError, IpcErrorCode, IpcResponse,
    IpcResponsePayload, IpcRouter, IpcSessionState, MAX_IPC_FRAME_BYTES,
};
use crate::PROTOCOL_VERSION;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Número mínimo de instâncias simultâneas do Named Pipe overlapped exigido no MVP (seção 5.2 / B4).
pub const MIN_PIPE_INSTANCES: u32 = 2;
const DEFAULT_PIPE_BUFFER_BYTES: u32 = 64 * 1024;
const DEFAULT_PIPE_TIMEOUT_MS: u32 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipeError {
    UnsupportedPlatform,
    InvalidConfig(String),
    Win32(String),
    Io(String),
    Timeout,
    Disconnected,
    Protocol(IpcError),
}

impl std::fmt::Display for PipeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedPlatform => {
                write!(f, "Named Pipe nativo requer plataforma Windows x64")
            }
            Self::InvalidConfig(m) => write!(f, "configuração de Named Pipe inválida: {m}"),
            Self::Win32(m) => write!(f, "falha Win32 no Named Pipe: {m}"),
            Self::Io(m) => write!(f, "erro de E/S no Named Pipe: {m}"),
            Self::Timeout => write!(f, "timeout de comunicação no Named Pipe"),
            Self::Disconnected => write!(f, "conexão Named Pipe encerrada pela outra ponta"),
            Self::Protocol(e) => write!(f, "erro de protocolo IPC: {e}"),
        }
    }
}

impl std::error::Error for PipeError {}

impl From<IpcError> for PipeError {
    fn from(value: IpcError) -> Self {
        Self::Protocol(value)
    }
}

/// Gera o nome padrão do Named Pipe local isolado para o usuário atual.
pub fn default_pipe_name() -> String {
    let raw_user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
    let sanitized: String = raw_user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    let suffix = if sanitized.is_empty() {
        "local".to_string()
    } else {
        sanitized.to_ascii_lowercase()
    };
    format!(r"\\.\pipe\izanagi-ipc-v{PROTOCOL_VERSION}-{suffix}")
}

#[derive(Debug, Clone)]
pub struct NamedPipeServerConfig {
    pub pipe_name: String,
    pub instance_count: u32,
}

impl NamedPipeServerConfig {
    pub fn new(pipe_name: impl Into<String>, instance_count: u32) -> Result<Self, PipeError> {
        let pipe_name = pipe_name.into();
        if !pipe_name.starts_with(r"\\.\pipe\") {
            return Err(PipeError::InvalidConfig(format!(
                "nome de pipe deve começar com \\\\.\\pipe\\: {pipe_name}"
            )));
        }
        if instance_count < MIN_PIPE_INSTANCES {
            return Err(PipeError::InvalidConfig(format!(
                "instance_count ({instance_count}) deve ser >= {MIN_PIPE_INSTANCES}"
            )));
        }
        Ok(Self {
            pipe_name,
            instance_count,
        })
    }
}

#[derive(Debug, Clone)]
pub struct UiSpawnArgs {
    pub executable: PathBuf,
    pub pipe_name: String,
    pub auth_token: String,
    pub daemon_pid: u32,
    pub extra_args: Vec<String>,
}

/// Concede explicitamente permissão de foco ao `daemon_pid` via Win32 `AllowSetForegroundWindow`
/// antes de enviar `OpenUi`.
pub fn allow_set_foreground_for_pid(daemon_pid: u32) -> Result<(), PipeError> {
    if daemon_pid == 0 {
        return Err(PipeError::InvalidConfig(
            "daemon_pid inválido (0) para AllowSetForegroundWindow".to_string(),
        ));
    }

    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
        unsafe { AllowSetForegroundWindow(daemon_pid) }.map_err(|err| {
            PipeError::Win32(format!("AllowSetForegroundWindow({daemon_pid}): {err}"))
        })
    }

    #[cfg(not(windows))]
    {
        let _ = daemon_pid;
        Err(PipeError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::thread::{self, JoinHandle};
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, SetHandleInformation, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
        ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
        HANDLE_FLAGS, HANDLE_FLAG_INHERIT, HLOCAL, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_FIRST_PIPE_INSTANCE,
        FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateProcessW, DeleteProcThreadAttributeList, GetCurrentProcess,
        InitializeProcThreadAttributeList, OpenProcessToken, ResetEvent, SetEvent,
        UpdateProcThreadAttribute, WaitForMultipleObjects, WaitForSingleObject,
        EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, STARTUPINFOEXW,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn path_to_wide_null(p: &std::path::Path) -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct OwnedHandle(HANDLE);

    // SAFETY: Handles de kernel Win32 (pipes, eventos, processos) são transferíveis entre threads.
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl OwnedHandle {
        fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0 .0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// Descritor de segurança SDDL restrito exclusivamente ao SID do usuário atual do token do processo.
    pub(super) struct CurrentUserSecurityDescriptor {
        sd: PSECURITY_DESCRIPTOR,
        user_sid: String,
    }

    impl CurrentUserSecurityDescriptor {
        pub(super) fn create() -> Result<Self, PipeError> {
            let user_sid = query_current_user_sid()?;
            // DACL protegida (P) concedendo acesso total (GA) apenas ao SID do usuário atual.
            let sddl = format!("D:P(A;;GA;;;{user_sid})");
            let wide = to_wide_null(&sddl);
            let mut sd = PSECURITY_DESCRIPTOR::default();

            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR::from_raw(wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
            }
            .map_err(|e| {
                PipeError::Win32(format!(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW falhou: {e}"
                ))
            })?;

            Ok(Self { sd, user_sid })
        }

        pub(super) fn user_sid(&self) -> &str {
            &self.user_sid
        }

        pub(super) fn security_attributes(&self, inherit_handle: bool) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.sd.0,
                bInheritHandle: inherit_handle.into(),
            }
        }
    }

    impl Drop for CurrentUserSecurityDescriptor {
        fn drop(&mut self) {
            if !self.sd.0.is_null() {
                unsafe {
                    let _ = LocalFree(HLOCAL(self.sd.0));
                }
            }
        }
    }

    fn query_current_user_sid() -> Result<String, PipeError> {
        let mut raw_token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) }
            .map_err(|e| PipeError::Win32(format!("OpenProcessToken falhou: {e}")))?;
        let token = OwnedHandle(raw_token);

        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token.raw(), TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err(PipeError::Win32(
                "GetTokenInformation(TokenUser) retornou tamanho 0".to_string(),
            ));
        }

        let mut buffer = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token.raw(),
                TokenUser,
                Some(buffer.as_mut_ptr().cast::<c_void>()),
                needed,
                &mut needed,
            )
        }
        .map_err(|e| PipeError::Win32(format!("GetTokenInformation(TokenUser) falhou: {e}")))?;

        let token_user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        let mut sid_pwstr = PWSTR::null();
        unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr) }
            .map_err(|e| PipeError::Win32(format!("ConvertSidToStringSidW falhou: {e}")))?;

        let sid_str = unsafe { sid_pwstr.to_string() }
            .map_err(|e| PipeError::Win32(format!("SID UTF-16 inválido: {e}")));
        unsafe {
            let _ = LocalFree(HLOCAL(sid_pwstr.0.cast::<c_void>()));
        }
        sid_str
    }

    fn create_manual_reset_event(inherit: bool) -> Result<OwnedHandle, PipeError> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: inherit.into(),
        };
        let handle = unsafe {
            CreateEventW(
                if inherit { Some(&sa) } else { None },
                true,
                false,
                PCWSTR::null(),
            )
        }
        .map_err(|e| PipeError::Win32(format!("CreateEventW falhou: {e}")))?;
        Ok(OwnedHandle(handle))
    }

    fn is_disconnect_hresult(code: windows::core::HRESULT) -> bool {
        code == ERROR_BROKEN_PIPE.to_hresult() || code == ERROR_NO_DATA.to_hresult()
    }

    fn read_exact_overlapped(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: Option<HANDLE>,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<(), PipeError> {
        let mut offset = 0usize;
        while offset < buf.len() {
            unsafe {
                ResetEvent(io_event)
                    .map_err(|e| PipeError::Win32(format!("ResetEvent(read): {e}")))?;
            }
            let mut overlapped = OVERLAPPED::default();
            overlapped.hEvent = io_event;

            let res =
                unsafe { ReadFile(pipe, Some(&mut buf[offset..]), None, Some(&mut overlapped)) };
            match res {
                Ok(()) => {}
                Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                    wait_overlapped(pipe, io_event, stop_event, &overlapped, timeout_ms)?;
                }
                Err(err) if is_disconnect_hresult(err.code()) => {
                    return Err(PipeError::Disconnected);
                }
                Err(err) => {
                    return Err(PipeError::Io(format!("ReadFile falhou: {err}")));
                }
            }

            let mut transferred: u32 = 0;
            match unsafe { GetOverlappedResult(pipe, &overlapped, &mut transferred, false) } {
                Ok(()) => {
                    if transferred == 0 {
                        return Err(PipeError::Disconnected);
                    }
                    offset += transferred as usize;
                }
                Err(err) if is_disconnect_hresult(err.code()) => {
                    return Err(PipeError::Disconnected);
                }
                Err(err) => {
                    return Err(PipeError::Io(format!(
                        "GetOverlappedResult(read) falhou: {err}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn write_all_overlapped(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: Option<HANDLE>,
        buf: &[u8],
        timeout_ms: u32,
    ) -> Result<(), PipeError> {
        let mut offset = 0usize;
        while offset < buf.len() {
            unsafe {
                ResetEvent(io_event)
                    .map_err(|e| PipeError::Win32(format!("ResetEvent(write): {e}")))?;
            }
            let mut overlapped = OVERLAPPED::default();
            overlapped.hEvent = io_event;

            let res = unsafe { WriteFile(pipe, Some(&buf[offset..]), None, Some(&mut overlapped)) };
            match res {
                Ok(()) => {}
                Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                    wait_overlapped(pipe, io_event, stop_event, &overlapped, timeout_ms)?;
                }
                Err(err) if is_disconnect_hresult(err.code()) => {
                    return Err(PipeError::Disconnected);
                }
                Err(err) => {
                    return Err(PipeError::Io(format!("WriteFile falhou: {err}")));
                }
            }

            let mut transferred: u32 = 0;
            match unsafe { GetOverlappedResult(pipe, &overlapped, &mut transferred, false) } {
                Ok(()) => {
                    if transferred == 0 {
                        return Err(PipeError::Disconnected);
                    }
                    offset += transferred as usize;
                }
                Err(err) if is_disconnect_hresult(err.code()) => {
                    return Err(PipeError::Disconnected);
                }
                Err(err) => {
                    return Err(PipeError::Io(format!(
                        "GetOverlappedResult(write) falhou: {err}"
                    )));
                }
            }
        }
        Ok(())
    }

    fn wait_overlapped(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: Option<HANDLE>,
        overlapped: &OVERLAPPED,
        timeout_ms: u32,
    ) -> Result<(), PipeError> {
        let wait = if let Some(stop) = stop_event {
            let handles = [io_event, stop];
            unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) }
        } else {
            unsafe { WaitForSingleObject(io_event, timeout_ms) }
        };

        if wait == WAIT_OBJECT_0 {
            return Ok(());
        }

        unsafe {
            let _ = CancelIoEx(pipe, Some(overlapped));
            let mut dummy: u32 = 0;
            let _ = GetOverlappedResult(pipe, overlapped, &mut dummy, true);
        }

        if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            Err(PipeError::Disconnected)
        } else if wait == WAIT_TIMEOUT {
            Err(PipeError::Timeout)
        } else {
            Err(PipeError::Win32(format!(
                "espera overlapped falhou com WAIT_EVENT({})",
                wait.0
            )))
        }
    }

    fn read_framed_json<T: for<'de> serde::Deserialize<'de>>(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: Option<HANDLE>,
        timeout_ms: u32,
    ) -> Result<T, PipeError> {
        let mut len_buf = [0u8; 4];
        read_exact_overlapped(pipe, io_event, stop_event, &mut len_buf, timeout_ms)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 || len > MAX_IPC_FRAME_BYTES {
            return Err(PipeError::Protocol(IpcError::new(
                IpcErrorCode::InvalidRequest,
                format!("tamanho de quadro IPC inválido: {len} bytes"),
            )));
        }
        let mut payload = vec![0u8; len];
        read_exact_overlapped(pipe, io_event, stop_event, &mut payload, timeout_ms)?;
        Ok(decode_frame(&payload)?)
    }

    fn write_framed_json<T: serde::Serialize>(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: Option<HANDLE>,
        value: &T,
        timeout_ms: u32,
    ) -> Result<(), PipeError> {
        let frame = encode_frame(value)?;
        write_all_overlapped(pipe, io_event, stop_event, &frame, timeout_ms)
    }

    /// Servidor Named Pipe overlapped nativo (≥ 2 instâncias simultâneas) com DACL restrita ao usuário atual.
    pub struct NamedPipeServer {
        pipe_name: String,
        instance_count: u32,
        user_sid: String,
        stop_flag: Arc<AtomicBool>,
        stop_event: Arc<OwnedHandle>,
        workers: Vec<JoinHandle<()>>,
    }

    impl NamedPipeServer {
        pub fn start(
            config: NamedPipeServerConfig,
            router: Arc<IpcRouter>,
        ) -> Result<Self, PipeError> {
            let sd = CurrentUserSecurityDescriptor::create()?;
            let user_sid = sd.user_sid().to_string();
            let sa = sd.security_attributes(false);
            let pipe_wide = to_wide_null(&config.pipe_name);

            let mut pipe_handles = Vec::with_capacity(config.instance_count as usize);
            for idx in 0..config.instance_count {
                let open_mode = if idx == 0 {
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED
                };
                let pipe_mode =
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
                let handle = unsafe {
                    CreateNamedPipeW(
                        PCWSTR::from_raw(pipe_wide.as_ptr()),
                        FILE_FLAGS_AND_ATTRIBUTES(open_mode.0),
                        pipe_mode,
                        config.instance_count,
                        DEFAULT_PIPE_BUFFER_BYTES,
                        DEFAULT_PIPE_BUFFER_BYTES,
                        DEFAULT_PIPE_TIMEOUT_MS,
                        Some(&sa),
                    )
                };
                if handle.is_invalid() {
                    return Err(PipeError::Win32(format!(
                        "CreateNamedPipeW falhou na instância {idx}: {}",
                        windows::core::Error::from_win32()
                    )));
                }
                pipe_handles.push(OwnedHandle(handle));
            }
            // O kernel já copiou o descritor de segurança para os objetos de pipe criados.
            drop(sd);

            let stop_flag = Arc::new(AtomicBool::new(false));
            let stop_event = Arc::new(create_manual_reset_event(false)?);
            let mut workers = Vec::with_capacity(pipe_handles.len());

            for (idx, pipe_handle) in pipe_handles.into_iter().enumerate() {
                let worker_router = Arc::clone(&router);
                let worker_stop_flag = Arc::clone(&stop_flag);
                let worker_stop_event = Arc::clone(&stop_event);
                let worker = thread::Builder::new()
                    .name(format!("izanagi-ipc-{idx}"))
                    .spawn(move || {
                        run_pipe_instance_loop(
                            pipe_handle,
                            worker_router,
                            worker_stop_flag,
                            worker_stop_event,
                        );
                    })
                    .map_err(|e| {
                        PipeError::Io(format!("falha ao criar thread de pipe IPC: {e}"))
                    })?;
                workers.push(worker);
            }

            Ok(Self {
                pipe_name: config.pipe_name,
                instance_count: config.instance_count,
                user_sid,
                stop_flag,
                stop_event,
                workers,
            })
        }

        pub fn pipe_name(&self) -> &str {
            &self.pipe_name
        }

        pub fn instance_count(&self) -> u32 {
            self.instance_count
        }

        pub fn user_sid(&self) -> &str {
            &self.user_sid
        }

        pub fn shutdown(mut self) {
            self.stop_inner();
        }

        fn stop_inner(&mut self) {
            if !self.stop_flag.swap(true, Ordering::SeqCst) {
                unsafe {
                    let _ = SetEvent(self.stop_event.raw());
                }
            }
            for worker in self.workers.drain(..) {
                let _ = worker.join();
            }
        }
    }

    impl Drop for NamedPipeServer {
        fn drop(&mut self) {
            self.stop_inner();
        }
    }

    fn run_pipe_instance_loop(
        pipe: OwnedHandle,
        router: Arc<IpcRouter>,
        stop_flag: Arc<AtomicBool>,
        stop_event: Arc<OwnedHandle>,
    ) {
        let Ok(io_event) = create_manual_reset_event(false) else {
            return;
        };

        while !stop_flag.load(Ordering::SeqCst) {
            if unsafe { ResetEvent(io_event.raw()) }.is_err() {
                break;
            }
            let mut overlapped = OVERLAPPED::default();
            overlapped.hEvent = io_event.raw();

            let connect_res = unsafe { ConnectNamedPipe(pipe.raw(), Some(&mut overlapped)) };
            let connected = match connect_res {
                Ok(()) => true,
                Err(err) if err.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                Err(err) if err.code() == ERROR_IO_PENDING.to_hresult() => {
                    match wait_overlapped(
                        pipe.raw(),
                        io_event.raw(),
                        Some(stop_event.raw()),
                        &overlapped,
                        INFINITE,
                    ) {
                        Ok(()) => {
                            let mut dummy: u32 = 0;
                            unsafe {
                                GetOverlappedResult(pipe.raw(), &overlapped, &mut dummy, false)
                                    .is_ok()
                            }
                        }
                        Err(_) => false,
                    }
                }
                Err(_) => false,
            };

            if !connected || stop_flag.load(Ordering::SeqCst) {
                break;
            }

            let mut client_pid: u32 = 0;
            let pid_ok =
                unsafe { GetNamedPipeClientProcessId(pipe.raw(), &mut client_pid) }.is_ok();
            if !pid_ok {
                unsafe {
                    let _ = DisconnectNamedPipe(pipe.raw());
                }
                continue;
            }

            let mut session = IpcSessionState::new(client_pid);

            while !stop_flag.load(Ordering::SeqCst) {
                match read_framed_json::<IpcEnvelope>(
                    pipe.raw(),
                    io_event.raw(),
                    Some(stop_event.raw()),
                    if session.is_authenticated() {
                        INFINITE
                    } else {
                        3000
                    },
                ) {
                    Ok(envelope) => {
                        let response = router.handle_envelope(envelope, &mut session);
                        if write_framed_json(
                            pipe.raw(),
                            io_event.raw(),
                            Some(stop_event.raw()),
                            &response,
                            DEFAULT_PIPE_TIMEOUT_MS,
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(PipeError::Protocol(ipc_err)) => {
                        let response = IpcResponse::err(0, ipc_err);
                        let _ = write_framed_json(
                            pipe.raw(),
                            io_event.raw(),
                            Some(stop_event.raw()),
                            &response,
                            DEFAULT_PIPE_TIMEOUT_MS,
                        );
                        break;
                    }
                    Err(_) => break,
                }
            }

            // Desconexão do cliente: se havia planos `planning` não confirmados, executa DELETE.
            router.on_client_disconnected(session.is_authenticated());

            unsafe {
                let _ = DisconnectNamedPipe(pipe.raw());
            }
        }
    }

    /// Cliente Named Pipe overlapped com handshake autenticado e suporte a `AllowSetForegroundWindow`.
    pub struct NamedPipeClient {
        pipe: OwnedHandle,
        io_event: OwnedHandle,
        next_id: AtomicU64,
        daemon_pid: Option<u32>,
        timeout_ms: u32,
    }

    impl NamedPipeClient {
        pub fn connect(pipe_name: &str, timeout: Duration) -> Result<Self, PipeError> {
            let wide = to_wide_null(pipe_name);
            let timeout_ms = timeout.as_millis().clamp(100, 60_000) as u32;
            let deadline = std::time::Instant::now() + timeout;

            let handle = loop {
                let res = unsafe {
                    CreateFileW(
                        PCWSTR::from_raw(wide.as_ptr()),
                        GENERIC_READ.0 | GENERIC_WRITE.0,
                        FILE_SHARE_MODE(0),
                        None,
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED,
                        None,
                    )
                };
                match res {
                    Ok(h) => break h,
                    Err(err)
                        if err.code() == ERROR_PIPE_BUSY.to_hresult()
                            && std::time::Instant::now() < deadline =>
                    {
                        let remaining_ms = deadline
                            .saturating_duration_since(std::time::Instant::now())
                            .as_millis()
                            .clamp(10, 500) as u32;
                        let _ = unsafe {
                            WaitNamedPipeW(PCWSTR::from_raw(wide.as_ptr()), remaining_ms)
                        };
                    }
                    Err(err) => {
                        return Err(PipeError::Win32(format!(
                            "CreateFileW({pipe_name}) falhou: {err}"
                        )));
                    }
                }
            };

            let io_event = create_manual_reset_event(false)?;
            Ok(Self {
                pipe: OwnedHandle(handle),
                io_event,
                next_id: AtomicU64::new(1),
                daemon_pid: None,
                timeout_ms,
            })
        }

        pub fn connect_and_authenticate(
            pipe_name: &str,
            auth_token: &str,
            timeout: Duration,
        ) -> Result<Self, PipeError> {
            Self::connect_expected(pipe_name, auth_token, timeout, 0)
        }

        pub fn connect_expected(
            pipe_name: &str,
            auth_token: &str,
            timeout: Duration,
            expected: u32,
        ) -> Result<Self, PipeError> {
            let mut client = Self::connect(pipe_name, timeout)?;
            let mut server = 0;
            unsafe {
                windows::Win32::System::Pipes::GetNamedPipeServerProcessId(
                    client.pipe.raw(),
                    &mut server,
                )
            }
            .map_err(|e| PipeError::Win32(e.to_string()))?;
            if expected != 0 && server != expected {
                return Err(PipeError::Disconnected);
            }
            let resp = client.send_command(IpcCommand::Hello {
                protocol_version: PROTOCOL_VERSION,
                auth_token: auth_token.to_string(),
            })?;
            match resp.payload {
                IpcResponsePayload::HelloAck { daemon_pid, .. } => {
                    if daemon_pid != server {
                        return Err(PipeError::Disconnected);
                    }
                    client.daemon_pid = Some(daemon_pid);
                    Ok(client)
                }
                IpcResponsePayload::Error(err) => Err(PipeError::Protocol(err)),
                other => Err(PipeError::Protocol(IpcError::new(
                    IpcErrorCode::Internal,
                    format!("resposta inesperada para Hello: {other:?}"),
                ))),
            }
        }

        pub fn daemon_pid(&self) -> Option<u32> {
            self.daemon_pid
        }

        pub fn send_command(&mut self, command: IpcCommand) -> Result<IpcResponse, PipeError> {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let envelope = IpcEnvelope { id, command };
            write_framed_json(
                self.pipe.raw(),
                self.io_event.raw(),
                None,
                &envelope,
                self.timeout_ms,
            )?;
            read_framed_json::<IpcResponse>(
                self.pipe.raw(),
                self.io_event.raw(),
                None,
                self.timeout_ms,
            )
        }

        /// Executa `AllowSetForegroundWindow(daemon_pid)` antes de enviar `OpenUi`.
        pub fn open_ui_with_foreground_handoff(
            &mut self,
            daemon_pid: u32,
        ) -> Result<IpcResponse, PipeError> {
            let foreground_allowed = allow_set_foreground_for_pid(daemon_pid).is_ok();
            self.send_command(IpcCommand::OpenUi { foreground_allowed })
        }
    }

    /// Guarda RAII para `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, restringindo os handles herdados
    /// pelo processo filho exclusivamente à lista explícita fornecida (seção 5.2 / B4).
    pub struct HandleListAttributeGuard {
        // Alinhado a 8 bytes (Vec<u64>) para satisfazer alinhamento da lista opaca do Windows.
        _storage: Vec<u64>,
        handles: Vec<HANDLE>,
        attr_list: LPPROC_THREAD_ATTRIBUTE_LIST,
    }

    impl HandleListAttributeGuard {
        pub fn new(handles: Vec<HANDLE>) -> Result<Self, PipeError> {
            if handles.is_empty() {
                return Err(PipeError::InvalidConfig(
                    "PROC_THREAD_ATTRIBUTE_HANDLE_LIST exige pelo menos 1 handle explícito"
                        .to_string(),
                ));
            }
            for &h in &handles {
                if h.is_invalid() || h.0.is_null() {
                    return Err(PipeError::InvalidConfig(
                        "handle inválido fornecido a PROC_THREAD_ATTRIBUTE_HANDLE_LIST".to_string(),
                    ));
                }
            }

            let mut size: usize = 0;
            let _ = unsafe {
                InitializeProcThreadAttributeList(
                    LPPROC_THREAD_ATTRIBUTE_LIST::default(),
                    1,
                    0,
                    &mut size,
                )
            };
            if size == 0 {
                return Err(PipeError::Win32(
                    "InitializeProcThreadAttributeList retornou tamanho 0".to_string(),
                ));
            }

            let words = size.div_ceil(size_of::<u64>());
            let mut storage = vec![0u64; words];
            let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(storage.as_mut_ptr().cast::<c_void>());

            unsafe { InitializeProcThreadAttributeList(attr_list, 1, 0, &mut size) }.map_err(
                |e| PipeError::Win32(format!("InitializeProcThreadAttributeList falhou: {e}")),
            )?;

            let guard = Self {
                _storage: storage,
                handles,
                attr_list,
            };

            let cb_size = guard.handles.len() * size_of::<HANDLE>();
            unsafe {
                UpdateProcThreadAttribute(
                    guard.attr_list,
                    0,
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                    Some(guard.handles.as_ptr().cast::<c_void>()),
                    cb_size,
                    None,
                    None,
                )
            }
            .map_err(|e| {
                PipeError::Win32(format!(
                    "UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_HANDLE_LIST) falhou: {e}"
                ))
            })?;

            Ok(guard)
        }

        pub fn as_raw(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            self.attr_list
        }

        pub fn handle_count(&self) -> usize {
            self.handles.len()
        }
    }

    impl Drop for HandleListAttributeGuard {
        fn drop(&mut self) {
            if !self.attr_list.0.is_null() {
                unsafe {
                    DeleteProcThreadAttributeList(self.attr_list);
                }
            }
        }
    }

    pub struct SpawnedUiProcess {
        pid: u32,
        process_handle: OwnedHandle,
    }

    impl SpawnedUiProcess {
        pub(crate) fn exit_code(&self) -> Option<u32> {
            let mut code = 0;
            unsafe {
                windows::Win32::System::Threading::GetExitCodeProcess(
                    self.process_handle.raw(),
                    &mut code,
                )
            }
            .ok()?;
            Some(code)
        }
        pub fn pid(&self) -> u32 {
            self.pid
        }

        pub fn wait(&self, timeout: Duration) -> Result<bool, PipeError> {
            let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
            let wait = unsafe { WaitForSingleObject(self.process_handle.raw(), ms) };
            Ok(wait == WAIT_OBJECT_0)
        }
    }

    fn quote_windows_arg(arg: &str) -> String {
        if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
            return arg.to_string();
        }
        let mut out = String::from("\"");
        let mut backslashes = 0usize;
        for ch in arg.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    for _ in 0..(backslashes * 2 + 1) {
                        out.push('\\');
                    }
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    for _ in 0..backslashes {
                        out.push('\\');
                    }
                    backslashes = 0;
                    out.push(ch);
                }
            }
        }
        for _ in 0..(backslashes * 2) {
            out.push('\\');
        }
        out.push('"');
        out
    }

    /// Inicia o processo `--ui` isolando explicitamente a herança de handles via
    /// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (nenhum handle acidental de mídia/SQLite vaza ao filho).
    pub fn spawn_ui_process_isolated(args: &UiSpawnArgs) -> Result<SpawnedUiProcess, PipeError> {
        use std::io::Write;
        use std::os::windows::io::AsRawHandle;
        let (reader, mut writer) = std::io::pipe().map_err(|e| PipeError::Io(e.to_string()))?;
        let read = HANDLE(reader.as_raw_handle());
        if args.auth_token.len() > 256 {
            return Err(PipeError::Io("token longo".into()));
        }
        writer
            .write_all(args.auth_token.as_bytes())
            .map_err(|e| PipeError::Io(e.to_string()))?;
        drop(writer);
        unsafe { SetHandleInformation(read, HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
            .map_err(|e| PipeError::Win32(e.to_string()))?;
        let attr_guard = HandleListAttributeGuard::new(vec![read])?;
        let mut startup_info_ex = STARTUPINFOEXW::default();
        startup_info_ex.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup_info_ex.lpAttributeList = attr_guard.as_raw();

        let exe_str = args.executable.to_string_lossy();
        let mut parts = vec![
            quote_windows_arg(&exe_str),
            "--ui".to_string(),
            "--pipe".to_string(),
            quote_windows_arg(&args.pipe_name),
            "--auth-handle".to_string(),
            (read.0 as usize).to_string(),
            "--daemon-pid".to_string(),
            args.daemon_pid.to_string(),
        ];
        for extra in &args.extra_args {
            parts.push(quote_windows_arg(extra));
        }

        let cmd_line = parts.join(" ");
        let exe_wide = path_to_wide_null(&args.executable);
        let mut cmd_wide = to_wide_null(&cmd_line);
        let mut pi = PROCESS_INFORMATION::default();

        let create_res = unsafe {
            CreateProcessW(
                PCWSTR::from_raw(exe_wide.as_ptr()),
                PWSTR(cmd_wide.as_mut_ptr()),
                None,
                None,
                true, // obrigatório ao usar PROC_THREAD_ATTRIBUTE_HANDLE_LIST
                EXTENDED_STARTUPINFO_PRESENT,
                None,
                PCWSTR::null(),
                &startup_info_ex.StartupInfo,
                &mut pi,
            )
        };

        // Remove imediatamente a herdabilidade da leitura no processo pai após CreateProcessW.
        unsafe {
            let _ = SetHandleInformation(read, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0));
        }
        drop(attr_guard);

        create_res
            .map_err(|e| PipeError::Win32(format!("CreateProcessW(--ui isolado) falhou: {e}")))?;

        if !pi.hThread.is_invalid() && !pi.hThread.0.is_null() {
            unsafe {
                let _ = CloseHandle(pi.hThread);
            }
        }

        Ok(SpawnedUiProcess {
            pid: pi.dwProcessId,
            process_handle: OwnedHandle(pi.hProcess),
        })
    }
}

#[cfg(not(windows))]
mod non_win {
    use super::*;

    pub struct NamedPipeServer;
    impl NamedPipeServer {
        pub fn start(
            _config: NamedPipeServerConfig,
            _router: Arc<IpcRouter>,
        ) -> Result<Self, PipeError> {
            Err(PipeError::UnsupportedPlatform)
        }
        pub fn pipe_name(&self) -> &str {
            ""
        }
        pub fn instance_count(&self) -> u32 {
            0
        }
        pub fn user_sid(&self) -> &str {
            ""
        }
        pub fn shutdown(self) {}
    }

    pub struct NamedPipeClient;
    impl NamedPipeClient {
        pub fn connect_expected(_: &str, _: &str, _: Duration, _: u32) -> Result<Self, PipeError> {
            Err(PipeError::UnsupportedPlatform)
        }
        pub fn connect(_pipe_name: &str, _timeout: Duration) -> Result<Self, PipeError> {
            Err(PipeError::UnsupportedPlatform)
        }
        pub fn connect_and_authenticate(
            _pipe_name: &str,
            _auth_token: &str,
            _timeout: Duration,
        ) -> Result<Self, PipeError> {
            Err(PipeError::UnsupportedPlatform)
        }
        pub fn daemon_pid(&self) -> Option<u32> {
            None
        }
        pub fn send_command(&mut self, _command: IpcCommand) -> Result<IpcResponse, PipeError> {
            Err(PipeError::UnsupportedPlatform)
        }
        pub fn open_ui_with_foreground_handoff(
            &mut self,
            _daemon_pid: u32,
        ) -> Result<IpcResponse, PipeError> {
            Err(PipeError::UnsupportedPlatform)
        }
    }

    pub struct HandleListAttributeGuard;
    impl HandleListAttributeGuard {
        pub fn handle_count(&self) -> usize {
            0
        }
    }

    pub struct SpawnedUiProcess;
    impl SpawnedUiProcess {
        pub fn pid(&self) -> u32 {
            0
        }
        pub fn wait(&self, _timeout: Duration) -> Result<bool, PipeError> {
            Err(PipeError::UnsupportedPlatform)
        }
    }

    pub fn spawn_ui_process_isolated(_args: &UiSpawnArgs) -> Result<SpawnedUiProcess, PipeError> {
        Err(PipeError::UnsupportedPlatform)
    }
}

#[cfg(windows)]
pub use win::{
    spawn_ui_process_isolated, HandleListAttributeGuard, NamedPipeClient, NamedPipeServer,
    SpawnedUiProcess,
};

#[cfg(not(windows))]
pub use non_win::{
    spawn_ui_process_isolated, HandleListAttributeGuard, NamedPipeClient, NamedPipeServer,
    SpawnedUiProcess,
};
