use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

/// Alvo na tela de configurações que receberá o resultado do diálogo nativo do Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogTarget {
    BufferRoot,
    ExportRoot,
    Allowlist,
    Blocklist,
}

/// Requisição de diálogo nativo do Windows (`IFileOpenDialog`).
#[derive(Debug, Clone)]
pub enum DialogRequest {
    PickFolder {
        target: DialogTarget,
        title: String,
        initial_dir: Option<PathBuf>,
    },
    PickExecutables {
        target: DialogTarget,
        title: String,
        initial_dir: Option<PathBuf>,
    },
}

impl DialogRequest {
    pub fn target(&self) -> DialogTarget {
        match self {
            Self::PickFolder { target, .. } | Self::PickExecutables { target, .. } => *target,
        }
    }
}

/// Resultado retornado pela thread STA dedicada do diálogo nativo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogOutcome {
    FolderPicked {
        target: DialogTarget,
        path: PathBuf,
    },
    ExecutablesPicked {
        target: DialogTarget,
        paths: Vec<PathBuf>,
    },
    Cancelled {
        target: DialogTarget,
    },
    Error {
        target: DialogTarget,
        message: String,
    },
}

/// Entrada de janela aberta listada para seleção rápida em Allowlist / Blocklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWindowEntry {
    pub title: String,
    pub exe_name: String,
    pub exe_path: String,
}

/// Controlador não-bloqueante de diálogos Win32/COM (`IFileOpenDialog`).
///
/// Abre no máximo um diálogo por vez em uma thread STA dedicada (`COINIT_APARTMENTTHREADED`),
/// mantendo a thread de renderização `eframe`/`wgpu` sempre responsiva.
#[derive(Default)]
pub struct NativeDialogController {
    in_flight: Arc<AtomicBool>,
    rx: Option<mpsc::Receiver<DialogOutcome>>,
}

impl NativeDialogController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self) -> bool {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Inicia o diálogo nativo em thread STA dedicada. Retorna `false` se já houver diálogo aberto.
    pub fn launch(&mut self, request: DialogRequest, ctx: &egui::Context) -> bool {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let flag = Arc::clone(&self.in_flight);
        let ctx = ctx.clone();

        let spawn_res = std::thread::Builder::new()
            .name("izanagi-file-dialog".to_string())
            .spawn(move || {
                let outcome = run_dialog_sta(request);
                flag.store(false, Ordering::Release);
                let _ = tx.send(outcome);
                ctx.request_repaint();
            });

        if let Err(err) = spawn_res {
            self.in_flight.store(false, Ordering::Release);
            self.rx = None;
            crate::logging::log(format!("Falha ao iniciar thread de diálogo nativo: {err}"));
            return false;
        }

        true
    }

    /// Verifica sem bloquear se o diálogo nativo concluiu.
    pub fn poll(&mut self) -> Option<DialogOutcome> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok(outcome) => {
                self.rx = None;
                Some(outcome)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.rx = None;
                self.in_flight.store(false, Ordering::Release);
                None
            }
        }
    }
}

#[cfg(windows)]
fn run_dialog_sta(request: DialogRequest) -> DialogOutcome {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{HRESULT, PCWSTR};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx, CLSCTX_ALL,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
        FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST,
        FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };

    fn to_wide_null(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn extract_item_path(item: &IShellItem) -> Result<PathBuf, String> {
        let pwstr = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
            .map_err(|e| format!("GetDisplayName falhou: {e}"))?;
        let text = unsafe { pwstr.to_string() }.map_err(|e| format!("UTF-16 inválido: {e}"));
        unsafe {
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
        }
        text.map(PathBuf::from)
    }

    struct ComStaScope {
        should_uninit: bool,
    }

    impl Drop for ComStaScope {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    let target = request.target();
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        return DialogOutcome::Error {
            target,
            message: format!("Falha ao inicializar COM STA para o diálogo nativo: {hr}"),
        };
    }
    let _com_scope = ComStaScope {
        should_uninit: hr.is_ok() && hr != RPC_E_CHANGED_MODE,
    };

    let dialog: IFileOpenDialog =
        match unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL) } {
            Ok(d) => d,
            Err(err) => {
                return DialogOutcome::Error {
                    target,
                    message: format!("Não foi possível abrir o seletor do Windows: {err}"),
                };
            }
        };

    let base_opts = match unsafe { dialog.GetOptions() } {
        Ok(o) => o,
        Err(err) => {
            return DialogOutcome::Error {
                target,
                message: format!("Falha ao ler opções do seletor: {err}"),
            };
        }
    };

    let hr_cancelled = HRESULT::from_win32(ERROR_CANCELLED.0);

    match request {
        DialogRequest::PickFolder {
            target,
            title,
            initial_dir,
        } => {
            let opts = base_opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
            if let Err(err) = unsafe { dialog.SetOptions(opts) } {
                return DialogOutcome::Error {
                    target,
                    message: format!("Falha ao configurar seletor de pasta: {err}"),
                };
            }
            let title_w = to_wide_null(&title);
            let _ = unsafe { dialog.SetTitle(PCWSTR(title_w.as_ptr())) };
            if let Some(dir) = initial_dir.filter(|p| p.exists()) {
                let dir_w = to_wide_null(&dir.to_string_lossy());
                if let Ok(folder_item) = unsafe {
                    SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(
                        PCWSTR(dir_w.as_ptr()),
                        None,
                    )
                } {
                    let _ = unsafe { dialog.SetFolder(&folder_item) };
                }
            }

            if let Err(err) = unsafe { dialog.Show(HWND(std::ptr::null_mut())) } {
                if err.code() == hr_cancelled {
                    return DialogOutcome::Cancelled { target };
                }
                return DialogOutcome::Error {
                    target,
                    message: format!("Seletor de pasta falhou: {err}"),
                };
            }

            match unsafe { dialog.GetResult() }
                .map_err(|e| format!("Falha ao ler pasta selecionada: {e}"))
                .and_then(|item| extract_item_path(&item))
            {
                Ok(path) => DialogOutcome::FolderPicked { target, path },
                Err(message) => DialogOutcome::Error { target, message },
            }
        }
        DialogRequest::PickExecutables {
            target,
            title,
            initial_dir,
        } => {
            let opts = base_opts
                | FOS_FILEMUSTEXIST
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_ALLOWMULTISELECT;
            if let Err(err) = unsafe { dialog.SetOptions(opts) } {
                return DialogOutcome::Error {
                    target,
                    message: format!("Falha ao configurar seletor de executáveis: {err}"),
                };
            }
            let title_w = to_wide_null(&title);
            let _ = unsafe { dialog.SetTitle(PCWSTR(title_w.as_ptr())) };
            let filter_name = to_wide_null("Executáveis (*.exe)");
            let filter_spec = to_wide_null("*.exe");
            let specs = [COMDLG_FILTERSPEC {
                pszName: PCWSTR(filter_name.as_ptr()),
                pszSpec: PCWSTR(filter_spec.as_ptr()),
            }];
            if let Err(err) = unsafe { dialog.SetFileTypes(&specs) } {
                return DialogOutcome::Error {
                    target,
                    message: format!("Falha ao definir filtro *.exe: {err}"),
                };
            }
            let _ = unsafe { dialog.SetFileTypeIndex(1) };
            if let Some(dir) = initial_dir.filter(|p| p.exists()) {
                let dir_w = to_wide_null(&dir.to_string_lossy());
                if let Ok(folder_item) = unsafe {
                    SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(
                        PCWSTR(dir_w.as_ptr()),
                        None,
                    )
                } {
                    let _ = unsafe { dialog.SetFolder(&folder_item) };
                }
            }

            if let Err(err) = unsafe { dialog.Show(HWND(std::ptr::null_mut())) } {
                if err.code() == hr_cancelled {
                    return DialogOutcome::Cancelled { target };
                }
                return DialogOutcome::Error {
                    target,
                    message: format!("Seletor de executáveis falhou: {err}"),
                };
            }

            let items = match unsafe { dialog.GetResults() } {
                Ok(arr) => arr,
                Err(err) => {
                    return DialogOutcome::Error {
                        target,
                        message: format!("Falha ao ler arquivos selecionados: {err}"),
                    };
                }
            };
            let count = match unsafe { items.GetCount() } {
                Ok(c) => c,
                Err(err) => {
                    return DialogOutcome::Error {
                        target,
                        message: format!("Falha ao contar arquivos selecionados: {err}"),
                    };
                }
            };

            let mut paths = Vec::with_capacity(count as usize);
            for i in 0..count {
                if let Ok(item) = unsafe { items.GetItemAt(i) } {
                    if let Ok(path) = extract_item_path(&item) {
                        paths.push(path);
                    }
                }
            }
            if paths.is_empty() {
                DialogOutcome::Cancelled { target }
            } else {
                DialogOutcome::ExecutablesPicked { target, paths }
            }
        }
    }
}

#[cfg(not(windows))]
fn run_dialog_sta(request: DialogRequest) -> DialogOutcome {
    DialogOutcome::Error {
        target: request.target(),
        message: "Seletor nativo do Windows indisponível nesta plataforma.".to_string(),
    }
}

/// Enumera janelas visíveis de nível superior atualmente abertas (título + `.exe` + caminho),
/// filtrando janelas do próprio Izanagi, janelas invisíveis/cloaked e classes do shell.
#[cfg(windows)]
pub fn enumerate_open_windows() -> Vec<OpenWindowEntry> {
    use crate::detect::{exe_basename, is_ignored_shell_class, normalize_exe_key};
    use std::collections::BTreeSet;
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM};
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetClassNameW, GetWindowLongW, GetWindowTextLengthW,
        GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
    };

    fn query_exe_path(pid: u32) -> Option<String> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = vec![0u16; 32768];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(handle);
            ok.ok()?;
            String::from_utf16(&buf[..len as usize]).ok()
        }
    }

    fn resolve_uwp_child(host_hwnd: HWND, host_pid: u32) -> Option<u32> {
        struct Search {
            host_pid: u32,
            child_pid: u32,
        }
        unsafe extern "system" fn visit_child(h: HWND, data: LPARAM) -> BOOL {
            let st = &mut *(data.0 as *mut Search);
            let mut cpid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut cpid));
            if cpid != 0 && cpid != st.host_pid {
                st.child_pid = cpid;
                return false.into();
            }
            true.into()
        }
        let mut st = Search {
            host_pid,
            child_pid: 0,
        };
        unsafe {
            let _ = EnumChildWindows(
                host_hwnd,
                Some(visit_child),
                LPARAM(&mut st as *mut _ as isize),
            );
        }
        (st.child_pid != 0).then_some(st.child_pid)
    }

    struct Collector {
        self_pid: u32,
        seen: BTreeSet<(String, String)>,
        entries: Vec<OpenWindowEntry>,
    }

    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut Collector);
        if !IsWindowVisible(hwnd).as_bool() {
            return true.into();
        }
        let title_len = GetWindowTextLengthW(hwnd);
        if title_len <= 0 {
            return true.into();
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return true.into();
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return true.into();
        }
        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, &mut class_buf);
        if class_len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..class_len as usize]);
            if is_ignored_shell_class(&class_name) {
                return true.into();
            }
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == state.self_pid {
            return true.into();
        }

        let Some(mut exe_path) = query_exe_path(pid) else {
            return true.into();
        };
        if exe_basename(&normalize_exe_key(&exe_path)) == "applicationframehost.exe" {
            if let Some(child_pid) = resolve_uwp_child(hwnd, pid) {
                if let Some(child_path) = query_exe_path(child_pid) {
                    exe_path = child_path;
                }
            }
        }

        let norm = normalize_exe_key(&exe_path);
        let exe_name = std::path::Path::new(&exe_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| exe_basename(&norm).to_string());
        if exe_name.eq_ignore_ascii_case("izanagi.exe") {
            return true.into();
        }

        let mut title_buf = vec![0u16; (title_len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut title_buf);
        let title = String::from_utf16_lossy(&title_buf[..copied as usize])
            .trim()
            .to_string();
        if title.is_empty() {
            return true.into();
        }

        let dedup_key = (norm, title.to_ascii_lowercase());
        if state.seen.insert(dedup_key) {
            state.entries.push(OpenWindowEntry {
                title,
                exe_name,
                exe_path,
            });
        }
        true.into()
    }

    let mut collector = Collector {
        self_pid: std::process::id(),
        seen: BTreeSet::new(),
        entries: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut collector as *mut _ as isize));
    }
    collector.entries.sort_by(|a, b| {
        a.exe_name
            .to_ascii_lowercase()
            .cmp(&b.exe_name.to_ascii_lowercase())
            .then_with(|| a.title.to_ascii_lowercase().cmp(&b.title.to_ascii_lowercase()))
    });
    collector.entries
}

#[cfg(not(windows))]
pub fn enumerate_open_windows() -> Vec<OpenWindowEntry> {
    Vec::new()
}
