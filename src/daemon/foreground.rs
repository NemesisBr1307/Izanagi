use crate::detect::*;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::{
    core::PWSTR,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::Threading::*,
        UI::{Accessibility::*, WindowsAndMessaging::*},
    },
};

static CHANGED: AtomicBool = AtomicBool::new(true);
pub(super) struct Hook(HWINEVENTHOOK);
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
    process(id.pid).is_some_and(|(c, _)| c == id.process_creation_time_100ns)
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
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let (created, path) = process(pid)?;
        let name = std::path::Path::new(&path)
            .file_stem()?
            .to_string_lossy()
            .into_owned();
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
        DwmGetWindowAttribute(h, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4).ok()?;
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
        Some(ForegroundWindowSnapshot {
            runtime: ProcessRuntimeIdentity {
                hwnd: h.0 as u64,
                pid,
                process_creation_time_100ns: created,
            },
            persistent_identity: Some(GameIdentity::from_exe_path(path, name)),
            window_rect: rect(r),
            client_rect: rect(client),
            monitor: MonitorGeometry {
                bounds: rect(info.rcMonitor),
                dpi_scale_percent: GetDpiForWindow(h) * 100 / 96,
            },
            style: WindowStyleFlags {
                is_visible: IsWindowVisible(h).as_bool(),
                is_minimized: IsIconic(h).as_bool(),
                is_cloaked: cloaked != 0,
                is_borderless: GetWindowLongW(h, GWL_STYLE) as u32 & WS_CAPTION.0 == 0,
                is_own_process: pid == std::process::id(),
                is_desktop_or_shell: h == GetShellWindow() || h == GetDesktopWindow(),
                window_class,
            },
            wgc_available: windows::Graphics::Capture::GraphicsCaptureSession::IsSupported()
                .unwrap_or(false),
            has_audio_activity: false,
            module_probe: ModuleProbeStatus::Unavailable,
            is_screen_locked: false,
            is_system_suspended: false,
        })
    }
}
