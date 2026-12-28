//! Small Win32 helpers.

use windows::Win32::Foundation::HWND;

/// Explorer's taskbar window (`Shell_TrayWnd`), skipping the shell's own
/// tray window of the same class: apps must find that one first, so it sits
/// above Explorer's in the window order.
pub fn explorer_taskbar() -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
    let me = std::process::id();
    let mut after: Option<HWND> = None;
    loop {
        let hwnd = unsafe {
            FindWindowExW(
                None,
                after,
                windows::core::w!("Shell_TrayWnd"),
                windows::core::PCWSTR::null(),
            )
        }
        .ok()?;
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid != me {
            return Some(hwnd);
        }
        after = Some(hwnd);
    }
}

pub fn encode_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Marks a shell overlay window so Windows neither treats it as a fullscreen
/// app (suppressing Do Not Disturb) nor includes it in Alt+Tab / Win+Tab Peek.
pub fn mark_shell_overlay(hwnd: HWND) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Graphics::Dwm::{DWMWA_EXCLUDED_FROM_PEEK, DwmSetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::SetPropW;
    use windows::core::{BOOL, w};
    unsafe {
        let _ = SetPropW(
            hwnd,
            w!("NonRudeHWND"),
            Some(HANDLE(std::ptr::dangling_mut())),
        );
        let on = BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_EXCLUDED_FROM_PEEK,
            (&raw const on).cast(),
            size_of::<BOOL>() as u32,
        );
    }
}

/// Releases freed heap pages retained by the CRT/OS allocator back to Windows.
pub fn trim_process_heap() {
    use windows::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
    use windows::Win32::System::SystemServices::{
        HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
    };
    let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    unsafe {
        let _ = HeapSetInformation(
            None,
            HeapOptimizeResources,
            Some((&raw const info).cast()),
            size_of_val(&info),
        );
    }
}

/// Returns `true` when Windows client-area animations are enabled.
pub fn system_animations_enabled() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut enabled = windows::core::BOOL(1);
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();
    !ok || enabled.as_bool()
}

/// Returns `true` when Windows apps are configured to use the light theme.
pub fn apps_use_light_theme() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;
    let mut val = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut val).cast()),
            Some(&mut bytes),
        )
    }
    .is_ok();
    ok && val != 0
}

/// Returns the full executable path for `pid` when queryable with limited info.
pub fn process_path(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    (ok && len > 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

/// Returns just the executable file name (e.g. `"explorer.exe"`) for `pid`.
pub fn process_basename(pid: u32) -> Option<String> {
    let full = process_path(pid)?;
    full.rsplit(['\\', '/']).next().map(str::to_owned)
}

/// Puts the thread in per-monitor DPI mode until dropped, so window and
/// monitor rectangles are physical pixels on every monitor.
pub struct PhysicalDpi(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
impl PhysicalDpi {
    pub fn enter() -> Self {
        Self(unsafe {
            windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            )
        })
    }
}
impl Drop for PhysicalDpi {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            let _ = unsafe { windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(self.0) };
        }
    }
}
