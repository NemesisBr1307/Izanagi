use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Entrada de janela visível enumerada no Windows para `list_windows`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenWindowDto {
    pub title: String,
    pub exe_name: String,
    pub exe_path: String,
}

/// Anexa o console do processo pai sob `windows_subsystem = "windows"` apenas quando
/// `stdout` não está já redirecionado para pipe/arquivo, permitindo `--probe`, `--capabilities`,
/// `--help` e `--version` responderem tanto em terminal interativo quanto em `> arquivo.json`.
pub fn attach_parent_console_if_needed() {
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_UNKNOWN};
        use windows::Win32::System::Console::{
            AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
        };

        unsafe {
            let needs_attach = match GetStdHandle(STD_OUTPUT_HANDLE) {
                Ok(handle) => {
                    handle.is_invalid() || GetFileType(handle) == FILE_TYPE_UNKNOWN
                }
                Err(_) => true,
            };
            if needs_attach {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
        }
    }
}

/// Exibe `MessageBoxW` nativo quando `daemon.lock` já está ocupado por outra instância (ex.: v1).
pub fn show_daemon_lock_busy_dialog() {
    show_native_message_box(
        "Izanagi — Outra instância em execução",
        "O arquivo daemon.lock já está em uso por outra instância do Izanagi (por exemplo, a versão legada).\n\nFeche a instância ativa antes de iniciar novamente.",
        true,
    );
}

/// Exibe `MessageBoxW` nativo quando o Microsoft Edge WebView2 Runtime está ausente ou corrompido.
pub fn show_webview2_runtime_error_dialog(detail: &str) {
    let body = format!(
        "Não foi possível abrir a janela do Izanagi porque o Microsoft Edge WebView2 Runtime parece ausente ou corrompido.\n\nO motor de gravação e o ícone na bandeja continuam ativos.\n\nDetalhe técnico: {detail}"
    );
    show_native_message_box("Izanagi — WebView2 Runtime indisponível", &body, false);
}

fn show_native_message_box(title: &str, message: &str, is_error: bool) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND,
        };

        let title_w: Vec<u16> = std::ffi::OsStr::new(title)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let msg_w: Vec<u16> = std::ffi::OsStr::new(message)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let flags = MB_OK
            | MB_SETFOREGROUND
            | if is_error {
                MB_ICONERROR
            } else {
                MB_ICONWARNING
            };
        unsafe {
            let _ = MessageBoxW(
                HWND(std::ptr::null_mut()),
                PCWSTR(msg_w.as_ptr()),
                PCWSTR(title_w.as_ptr()),
                flags,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (title, message, is_error);
    }
}

/// Abre o diálogo nativo `IFileOpenDialog` para selecionar uma pasta em thread COM STA dedicada.
/// Usa obrigatoriamente `FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_DONTADDTORECENT`.
pub fn pick_folder_sta(
    title: String,
    initial_dir: Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    let handle = std::thread::Builder::new()
        .name("izanagi-folder-dialog".to_string())
        .spawn(move || run_folder_dialog_sta(&title, initial_dir))
        .map_err(|e| format!("falha ao iniciar thread STA de seleção de pasta: {e}"))?;
    handle
        .join()
        .map_err(|_| "thread STA de seleção de pasta falhou".to_string())?
}

/// Abre o diálogo nativo `IFileOpenDialog` para selecionar executáveis `.exe` em thread COM STA dedicada.
/// Usa obrigatoriamente `FOS_FORCEFILESYSTEM | FOS_NOCHANGEDIR | FOS_DONTADDTORECENT`.
pub fn pick_executables_sta(
    title: String,
    initial_dir: Option<PathBuf>,
) -> Result<Vec<PathBuf>, String> {
    let handle = std::thread::Builder::new()
        .name("izanagi-game-dialog".to_string())
        .spawn(move || run_executables_dialog_sta(&title, initial_dir))
        .map_err(|e| format!("falha ao iniciar thread STA de seleção de jogo: {e}"))?;
    handle
        .join()
        .map_err(|_| "thread STA de seleção de jogo falhou".to_string())?
}

#[cfg(windows)]
fn run_folder_dialog_sta(
    title: &str,
    initial_dir: Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{HRESULT, PCWSTR};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx, CLSCTX_ALL,
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
        FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST,
        FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
    };

    fn to_wide_null(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct ComScope(bool);
    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        return Err(format!("falha ao inicializar COM STA: {hr}"));
    }
    let _scope = ComScope(hr.is_ok() && hr != RPC_E_CHANGED_MODE);

    let dialog: IFileOpenDialog = unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL) }
        .map_err(|e| format!("falha ao criar IFileOpenDialog: {e}"))?;
    let base_opts = unsafe { dialog.GetOptions() }
        .map_err(|e| format!("falha ao ler opções do diálogo: {e}"))?;
    let opts = base_opts
        | FOS_PICKFOLDERS
        | FOS_FORCEFILESYSTEM
        | FOS_PATHMUSTEXIST
        | FOS_NOCHANGEDIR
        | FOS_DONTADDTORECENT;
    unsafe { dialog.SetOptions(opts) }
        .map_err(|e| format!("falha ao configurar opções do seletor de pasta: {e}"))?;

    let title_w = to_wide_null(title);
    let _ = unsafe { dialog.SetTitle(PCWSTR(title_w.as_ptr())) };

    if let Some(dir) = initial_dir.filter(|p| p.exists()) {
        let dir_w = to_wide_null(&dir.to_string_lossy());
        if let Ok(item) = unsafe {
            SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(
                PCWSTR(dir_w.as_ptr()),
                None,
            )
        } {
            let _ = unsafe { dialog.SetFolder(&item) };
        }
    }

    let hr_cancelled = HRESULT::from_win32(ERROR_CANCELLED.0);
    if let Err(err) = unsafe { dialog.Show(HWND(std::ptr::null_mut())) } {
        if err.code() == hr_cancelled {
            return Ok(None);
        }
        return Err(format!("seletor de pasta falhou: {err}"));
    }

    let item = unsafe { dialog.GetResult() }
        .map_err(|e| format!("falha ao obter pasta selecionada: {e}"))?;
    let pwstr = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
        .map_err(|e| format!("GetDisplayName falhou: {e}"))?;
    let text = unsafe { pwstr.to_string() }.map_err(|e| format!("UTF-16 inválido: {e}"));
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
    text.map(|p| Some(PathBuf::from(p)))
}

#[cfg(not(windows))]
fn run_folder_dialog_sta(
    _title: &str,
    _initial_dir: Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    Err("Seletor nativo IFileOpenDialog requer Windows 10/11".to_string())
}

#[cfg(windows)]
fn run_executables_dialog_sta(
    title: &str,
    initial_dir: Option<PathBuf>,
) -> Result<Vec<PathBuf>, String> {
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
        FOS_ALLOWMULTISELECT, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
        FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, SIGDN_FILESYSPATH,
    };

    fn to_wide_null(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct ComScope(bool);
    impl Drop for ComScope {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    if hr.is_err() && hr != RPC_E_CHANGED_MODE {
        return Err(format!("falha ao inicializar COM STA: {hr}"));
    }
    let _scope = ComScope(hr.is_ok() && hr != RPC_E_CHANGED_MODE);

    let dialog: IFileOpenDialog = unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL) }
        .map_err(|e| format!("falha ao criar IFileOpenDialog: {e}"))?;
    let base_opts = unsafe { dialog.GetOptions() }
        .map_err(|e| format!("falha ao ler opções do diálogo: {e}"))?;
    let opts = base_opts
        | FOS_FILEMUSTEXIST
        | FOS_FORCEFILESYSTEM
        | FOS_PATHMUSTEXIST
        | FOS_ALLOWMULTISELECT
        | FOS_NOCHANGEDIR
        | FOS_DONTADDTORECENT;
    unsafe { dialog.SetOptions(opts) }
        .map_err(|e| format!("falha ao configurar opções do seletor de executáveis: {e}"))?;

    let title_w = to_wide_null(title);
    let _ = unsafe { dialog.SetTitle(PCWSTR(title_w.as_ptr())) };

    let filter_name = to_wide_null("Executáveis (*.exe)");
    let filter_spec = to_wide_null("*.exe");
    let specs = [COMDLG_FILTERSPEC {
        pszName: PCWSTR(filter_name.as_ptr()),
        pszSpec: PCWSTR(filter_spec.as_ptr()),
    }];
    unsafe { dialog.SetFileTypes(&specs) }
        .map_err(|e| format!("falha ao definir filtro *.exe: {e}"))?;
    let _ = unsafe { dialog.SetFileTypeIndex(1) };

    if let Some(dir) = initial_dir.filter(|p| p.exists()) {
        let dir_w = to_wide_null(&dir.to_string_lossy());
        if let Ok(item) = unsafe {
            SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(
                PCWSTR(dir_w.as_ptr()),
                None,
            )
        } {
            let _ = unsafe { dialog.SetFolder(&item) };
        }
    }

    let hr_cancelled = HRESULT::from_win32(ERROR_CANCELLED.0);
    if let Err(err) = unsafe { dialog.Show(HWND(std::ptr::null_mut())) } {
        if err.code() == hr_cancelled {
            return Ok(Vec::new());
        }
        return Err(format!("seletor de executáveis falhou: {err}"));
    }

    let items = unsafe { dialog.GetResults() }
        .map_err(|e| format!("falha ao ler arquivos selecionados: {e}"))?;
    let count = unsafe { items.GetCount() }
        .map_err(|e| format!("falha ao contar arquivos selecionados: {e}"))?;

    let mut paths = Vec::with_capacity(count as usize);
    for idx in 0..count {
        if let Ok(item) = unsafe { items.GetItemAt(idx) } {
            if let Ok(pwstr) = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) } {
                let text = unsafe { pwstr.to_string() };
                unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
                if let Ok(path) = text {
                    paths.push(PathBuf::from(path));
                }
            }
        }
    }
    Ok(paths)
}

#[cfg(not(windows))]
fn run_executables_dialog_sta(
    _title: &str,
    _initial_dir: Option<PathBuf>,
) -> Result<Vec<PathBuf>, String> {
    Err("Seletor nativo IFileOpenDialog requer Windows 10/11".to_string())
}

/// Abre o Windows Explorer selecionando o arquivo exportado via `explorer.exe /select,"<arquivo>"`,
/// diretamente sem `cmd.exe` nem shell.
pub fn reveal_file_in_explorer(path: &Path) -> Result<(), String> {
    let raw = path.to_string_lossy();
    if raw.trim().is_empty()
        || raw.contains('\0')
        || raw.contains('\r')
        || raw.contains('\n')
        || raw.contains('"')
    {
        return Err("caminho inválido para abrir no Explorer".to_string());
    }
    if !path.exists() {
        return Err("arquivo exportado não encontrado em disco".to_string());
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{raw}\""))
            .spawn()
            .map_err(|e| format!("falha ao iniciar explorer.exe: {e}"))?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        Err("Explorer do Windows indisponível nesta plataforma".to_string())
    }
}

/// Enumera janelas visíveis de nível superior no Windows para `list_windows`.
#[cfg(windows)]
pub fn enumerate_open_windows() -> Vec<OpenWindowDto> {
    use izanagi_core::detect::{exe_basename, is_ignored_shell_class, normalize_exe_key};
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
        entries: Vec<OpenWindowDto>,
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
        let exe_name = Path::new(&exe_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| exe_basename(&norm).to_string());
        if exe_name.eq_ignore_ascii_case("izanagi.exe")
            || exe_name.eq_ignore_ascii_case("izanagi-tauri.exe")
        {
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
            state.entries.push(OpenWindowDto {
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
pub fn enumerate_open_windows() -> Vec<OpenWindowDto> {
    Vec::new()
}

/// Callbacks da janela Win32 oculta top-level para `WM_QUERYENDSESSION` e `WM_ENDSESSION`.
pub struct SessionEndCallbacks {
    pub on_query_end_session: Box<dyn Fn() + Send + Sync>,
    pub on_end_session_cancelled: Box<dyn Fn() + Send + Sync>,
    pub on_end_session_confirmed: Box<dyn Fn() + Send + Sync>,
}

/// Janela Win32 top-level oculta (sem WebView, fora de `HWND_MESSAGE`) dedicada a receber
/// `WM_QUERYENDSESSION` e `WM_ENDSESSION` do Windows mesmo quando `main` está destruída.
pub struct SessionShutdownMonitor {
    #[cfg(windows)]
    hwnd_raw: usize,
    #[cfg(windows)]
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SessionShutdownMonitor {
    #[cfg(windows)]
    pub fn start(callbacks: SessionEndCallbacks) -> Result<Self, String> {
        use std::os::windows::ffi::OsStrExt;
        use std::sync::mpsc;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowLongPtrW,
            PostQuitMessage, RegisterClassW, SetWindowLongPtrW, TranslateMessage, CREATESTRUCTW,
            CW_USEDEFAULT, GWLP_USERDATA, MSG, WM_DESTROY, WM_ENDSESSION, WM_NCCREATE,
            WM_QUERYENDSESSION, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
        };

        unsafe extern "system" fn wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            match msg {
                WM_NCCREATE => {
                    let cs = lparam.0 as *const CREATESTRUCTW;
                    if !cs.is_null() {
                        let ptr = (*cs).lpCreateParams as isize;
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);
                    }
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
                WM_QUERYENDSESSION => {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SessionEndCallbacks;
                    if !ptr.is_null() {
                        ((*ptr).on_query_end_session)();
                    }
                    LRESULT(1)
                }
                WM_ENDSESSION => {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const SessionEndCallbacks;
                    if !ptr.is_null() {
                        if wparam.0 == 0 {
                            ((*ptr).on_end_session_cancelled)();
                        } else {
                            ((*ptr).on_end_session_confirmed)();
                        }
                    }
                    LRESULT(0)
                }
                WM_DESTROY => {
                    let ptr = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut SessionEndCallbacks;
                    if !ptr.is_null() {
                        drop(Box::from_raw(ptr));
                    }
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }

        let (tx, rx) = mpsc::sync_channel::<Result<usize, String>>(1);
        let thread = std::thread::Builder::new()
            .name("izanagi-endsession-hwnd".to_string())
            .spawn(move || unsafe {
                let hmodule = match GetModuleHandleW(None) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(format!("GetModuleHandleW falhou: {e}")));
                        return;
                    }
                };
                let class_name: Vec<u16> = std::ffi::OsStr::new("IzanagiSessionMonitorWnd")
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                let wnd_class = WNDCLASSW {
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: HINSTANCE(hmodule.0),
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wnd_class);

                let boxed = Box::into_raw(Box::new(callbacks));
                let title_w: Vec<u16> = std::ffi::OsStr::new("Izanagi")
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                let hwnd = match CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    PCWSTR(class_name.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    WS_OVERLAPPED,
                    CW_USEDEFAULT,
                    CW_USEDEFAULT,
                    0,
                    0,
                    HWND(std::ptr::null_mut()),
                    None,
                    HINSTANCE(hmodule.0),
                    Some(boxed.cast()),
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        drop(Box::from_raw(boxed));
                        let _ = tx.send(Err(format!("CreateWindowExW falhou: {e}")));
                        return;
                    }
                };

                let _ = tx.send(Ok(hwnd.0 as usize));

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .map_err(|e| format!("falha ao iniciar thread de WM_ENDSESSION: {e}"))?;

        let hwnd_raw = rx
            .recv()
            .map_err(|_| "canal de criação da janela WM_ENDSESSION encerrado".to_string())??;
        Ok(Self {
            hwnd_raw,
            thread: Some(thread),
        })
    }

    #[cfg(not(windows))]
    pub fn start(_callbacks: SessionEndCallbacks) -> Result<Self, String> {
        Ok(Self {})
    }

    pub fn stop(&mut self) {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};

            if self.hwnd_raw != 0 {
                let hwnd = HWND(self.hwnd_raw as *mut std::ffi::c_void);
                unsafe {
                    let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                self.hwnd_raw = 0;
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for SessionShutdownMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}
