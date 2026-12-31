use crate::detect::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::{
    core::{Interface, HRESULT, PWSTR},
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        Media::Audio::{
            eConsole, eRender, AudioSessionStateActive, IAudioSessionControl2,
            IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator,
        },
        System::{
            Com::{CoCreateInstance, CLSCTX_ALL},
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W,
                TH32CS_SNAPMODULE, TH32CS_SNAPMODULE32,
            },
            Threading::*,
        },
        UI::{Accessibility::*, WindowsAndMessaging::*},
    },
};

static CHANGED: AtomicBool = AtomicBool::new(true);

const MODULE_PROBE_CACHE_TTL: Duration = Duration::from_secs(5);
const GRAPHICS_DLL_NAMES: &[&str] = &[
    "dxgi.dll",
    "d3d11.dll",
    "d3d12.dll",
    "vulkan-1.dll",
    "opengl32.dll",
];

type ModuleProbeCacheEntry = (u32, u64, Instant, ModuleProbeStatus);

fn module_probe_cache() -> &'static Mutex<Option<ModuleProbeCacheEntry>> {
    static CACHE: OnceLock<Mutex<Option<ModuleProbeCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub struct Hook(HWINEVENTHOOK);
impl Hook {
    pub fn install() -> Self {
        unsafe extern "system" fn changed(
            _: HWINEVENTHOOK,
            _: u32,
            _: HWND,
            _: i32,
            _: i32,
            _: u32,
            _: u32,
        ) {
            CHANGED.store(true, Ordering::Release);
        }
        Self(unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(changed),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        })
    }
}
impl Drop for Hook {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWinEvent(self.0);
        }
    }
}
pub fn changed() -> bool {
    CHANGED.swap(false, Ordering::AcqRel)
}
pub fn current() -> u64 {
    unsafe { GetForegroundWindow().0 as u64 }
}

pub fn is_window_valid(hwnd: u64) -> bool {
    if hwnd == 0 {
        return false;
    }
    let h = HWND(hwnd as *mut std::ffi::c_void);
    unsafe { IsWindow(h).as_bool() }
}

pub fn is_minimized(hwnd: u64) -> bool {
    if hwnd == 0 {
        return false;
    }
    let h = HWND(hwnd as *mut std::ffi::c_void);
    unsafe { IsWindow(h).as_bool() && IsIconic(h).as_bool() }
}

// O PID vem do handle de processo criado pelo daemon, nunca de um HWND enviado por IPC.
pub fn signal_ui(pid: u32, close: bool) -> bool {
    struct Target {
        pid: u32,
        window: HWND,
    }
    unsafe extern "system" fn visit(h: HWND, data: LPARAM) -> BOOL {
        let target = &mut *(data.0 as *mut Target);
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid != target.pid || !IsWindowVisible(h).as_bool() || GetWindowTextLengthW(h) == 0 {
            return true.into();
        }
        target.window = h;
        false.into()
    }
    let mut target = Target {
        pid,
        window: HWND::default(),
    };
    unsafe {
        let _ = EnumWindows(Some(visit), LPARAM(&mut target as *mut _ as isize));
        let h = target.window;
        if h.is_invalid() {
            return false;
        }
        if close {
            let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
        } else {
            if IsIconic(h).as_bool() {
                let _ = ShowWindowAsync(h, SW_RESTORE);
                return false;
            }
            let focused = SetForegroundWindow(h).as_bool();
            if !focused {
                let _ = FlashWindow(h, true);
            }
            crate::logging::log(format!(
                "UI visível pid={pid} HWND={:?} foco={focused}",
                h.0
            ));
        }
        true
    }
}

fn process(pid: u32) -> Option<(u64, String)> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut created = FILETIME::default();
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let times = GetProcessTimes(
            handle,
            &mut created,
            &mut FILETIME::default(),
            &mut FILETIME::default(),
            &mut FILETIME::default(),
        );
        let path = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        times.ok()?;
        path.ok()?;
        Some((
            (created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64,
            String::from_utf16(&buf[..len as usize]).ok()?,
        ))
    }
}

pub fn alive(id: &ProcessRuntimeIdentity) -> bool {
    // Não confunda falha temporária ao consultar o caminho do processo com saída.
    unsafe {
        let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id.pid) {
            Ok(h) => h,
            Err(e) => return e.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        };
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let times = GetProcessTimes(handle, &mut created, &mut exited,
                                    &mut FILETIME::default(), &mut FILETIME::default());
        let _ = CloseHandle(handle);
        times.is_err() || (exited.dwLowDateTime == 0 && exited.dwHighDateTime == 0
            && ((created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64)
                == id.process_creation_time_100ns)
    }
}

/// Resolve o processo filho real hospedado dentro de `ApplicationFrameHost.exe` (apps/jogos UWP/Xbox).
fn resolve_uwp_child_pid(host_hwnd: HWND, host_pid: u32) -> Option<u32> {
    struct Search {
        host_pid: u32,
        child_pid: u32,
    }
    unsafe extern "system" fn visit_child(h: HWND, data: LPARAM) -> BOOL {
        let state = &mut *(data.0 as *mut Search);
        let mut child_pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut child_pid));
        if child_pid != 0 && child_pid != state.host_pid {
            state.child_pid = child_pid;
            return false.into();
        }
        true.into()
    }
    let mut state = Search {
        host_pid,
        child_pid: 0,
    };
    unsafe {
        let _ = EnumChildWindows(
            host_hwnd,
            Some(visit_child),
            LPARAM(&mut state as *mut _ as isize),
        );
    }
    (state.child_pid != 0).then_some(state.child_pid)
}

/// Sonda os módulos carregados do processo via ToolHelp para detectar DLLs gráficas
/// (`d3d11.dll`, `d3d12.dll`, `vulkan-1.dll`, `opengl32.dll`), tratando `ERROR_ACCESS_DENIED`
/// (ex.: anti-cheat) como sinal neutro e fazendo cache curto por `(pid, creation_time)`.
fn probe_process_modules(pid: u32, created: u64) -> ModuleProbeStatus {
    let now = Instant::now();
    if let Ok(guard) = module_probe_cache().lock() {
        if let Some((cached_pid, cached_created, cached_at, status)) = guard.as_ref() {
            if *cached_pid == pid
                && *cached_created == created
                && now.duration_since(*cached_at) < MODULE_PROBE_CACHE_TTL
            {
                return status.clone();
            }
        }
    }

    let status = probe_process_modules_uncached(pid);

    if let Ok(mut guard) = module_probe_cache().lock() {
        *guard = Some((pid, created, now, status.clone()));
    }
    status
}

fn probe_process_modules_uncached(pid: u32) -> ModuleProbeStatus {
    let hr_access_denied = HRESULT::from_win32(ERROR_ACCESS_DENIED.0);
    let hr_partial_copy = HRESULT::from_win32(ERROR_PARTIAL_COPY.0);
    let hr_bad_length = HRESULT::from_win32(ERROR_BAD_LENGTH.0);

    let snap = {
        let mut handle_res = None;
        for _ in 0..3 {
            match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) }
            {
                Ok(h) => {
                    handle_res = Some(Ok(h));
                    break;
                }
                Err(err) if err.code() == hr_bad_length => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(err) => {
                    handle_res = Some(Err(err));
                    break;
                }
            }
        }
        match handle_res {
            Some(Ok(h)) => h,
            Some(Err(err)) if err.code() == hr_access_denied => {
                return ModuleProbeStatus::AccessDenied;
            }
            Some(Err(err)) if err.code() == hr_partial_copy => {
                return ModuleProbeStatus::PartialSnapshot;
            }
            _ => return ModuleProbeStatus::Unavailable,
        }
    };

    let mut loaded = Vec::new();
    unsafe {
        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        if Module32FirstW(snap, &mut entry).is_ok() {
            loop {
                let nul = entry
                    .szModule
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szModule.len());
                let module_name =
                    String::from_utf16_lossy(&entry.szModule[..nul]).to_ascii_lowercase();
                if GRAPHICS_DLL_NAMES.iter().any(|&dll| dll == module_name)
                    && !loaded.iter().any(|existing| existing == &module_name)
                {
                    loaded.push(module_name);
                }
                entry.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
                if Module32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }

    ModuleProbeStatus::Loaded(loaded)
}

/// Verifica se o PID possui uma sessão de áudio WASAPI ativa no endpoint de renderização padrão.
/// Serve como evidência complementar quando `ToolHelp` retorna `AccessDenied` (ex.: anti-cheat).
fn has_active_audio_session(pid: u32) -> bool {
    unsafe {
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return false;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
            return false;
        };
        let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return false;
        };
        let Ok(sessions) = manager.GetSessionEnumerator() else {
            return false;
        };
        let Ok(count) = sessions.GetCount() else {
            return false;
        };
        for idx in 0..count {
            let Ok(ctrl) = sessions.GetSession(idx) else {
                continue;
            };
            if ctrl.GetState().ok() != Some(AudioSessionStateActive) {
                continue;
            }
            if let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() {
                if ctrl2.GetProcessId().ok() == Some(pid) {
                    return true;
                }
            }
        }
        false
    }
}

pub fn snapshot() -> Option<ForegroundWindowSnapshot> {
    use windows::Win32::System::StationsAndDesktops::*;
    use windows::Win32::UI::HiDpi::*;
    fn rect(r: RECT) -> RectPx {
        RectPx {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
    unsafe {
        let desktop = OpenInputDesktop(Default::default(), false, DESKTOP_READOBJECTS).ok()?;
        let _ = CloseDesktop(desktop);
        let h = GetForegroundWindow();
        if h.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let (mut created, mut path) = process(pid)?;
        let mut resolved_pid = pid;
        if exe_basename(&normalize_exe_key(&path)) == "applicationframehost.exe" {
            if let Some(child_pid) = resolve_uwp_child_pid(h, pid) {
                if let Some((child_created, child_path)) = process(child_pid) {
                    resolved_pid = child_pid;
                    created = child_created;
                    path = child_path;
                }
            }
        }
        // Cache limitado ao processo em foco. Não varrer manifests a cada reconciliação.
        thread_local! { static NAME: std::cell::RefCell<Option<(u32,u64,String)>> = const { std::cell::RefCell::new(None) }; }
        let name = NAME.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some((p, t, name)) = slot.as_ref() {
                if *p == resolved_pid && *t == created {
                    return name.clone();
                }
            }
            let mut title = [0u16; 512];
            let len = GetWindowTextW(h, &mut title);
            let name = crate::detect::names::resolve(
                &path,
                &String::from_utf16_lossy(&title[..len.max(0) as usize]),
                || crate::detect::names::version_names(&path),
            );
            *slot = Some((resolved_pid, created, name.clone()));
            name
        });
        let mut class = [0u16; 256];
        let n = GetClassNameW(h, &mut class);
        if n == 0 {
            return None;
        }
        let window_class = String::from_utf16_lossy(&class[..n as usize]);
        let mut r = RECT::default();
        let mut client = RECT::default();
        GetClientRect(h, &mut client).ok()?;
        if DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut r as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
        {
            GetWindowRect(h, &mut r).ok()?;
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut info)
            .ok()
            .ok()?;
        if GetForegroundWindow() != h {
            return None;
        }
        let dpi = GetDpiForWindow(h);
        let dpi_scale_percent = if dpi == 0 { 100 } else { dpi * 100 / 96 };
        let module_probe = if resolved_pid == std::process::id() {
            ModuleProbeStatus::Unavailable
        } else {
            probe_process_modules(resolved_pid, created)
        };
        let has_audio_activity = if resolved_pid == std::process::id() {
            false
        } else {
            has_active_audio_session(resolved_pid)
        };
        Some(ForegroundWindowSnapshot {
            runtime: ProcessRuntimeIdentity {
                hwnd: h.0 as u64,
                pid: resolved_pid,
                process_creation_time_100ns: created,
            },
            persistent_identity: Some(GameIdentity::from_exe_path(path, name)),
            window_rect: rect(r),
            client_rect: rect(client),
            monitor: MonitorGeometry {
                bounds: rect(info.rcMonitor),
                dpi_scale_percent,
            },
            style: WindowStyleFlags {
                extended_style: GetWindowLongW(h, GWL_EXSTYLE) as u32,
                is_visible: IsWindowVisible(h).as_bool(),
                is_minimized: IsIconic(h).as_bool(),
                is_cloaked: cloaked != 0,
                is_borderless: GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION.0 == 0,
                is_own_process: resolved_pid == std::process::id(),
                is_desktop_or_shell: h == GetShellWindow() || h == GetDesktopWindow(),
                window_class,
            },
            wgc_available: windows::Graphics::Capture::GraphicsCaptureSession::IsSupported()
                .unwrap_or(false),
            has_audio_activity,
            module_probe,
            is_screen_locked: false,
            is_system_suspended: false,
        })
    }
}
