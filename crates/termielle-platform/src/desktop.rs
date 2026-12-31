//! Content-free display/fullscreen metadata; no titles, input or desktop pixels.
use windows::{
    Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
        UI::WindowsAndMessaging::*,
    },
    core::BOOL,
};
#[derive(Clone, Debug)]
pub struct Display {
    pub device: String,
    pub bounds: (i32, i32, i32, i32),
    pub primary: bool,
    pub handle: HMONITOR,
}
unsafe extern "system" fn enum_display(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    parameter: LPARAM,
) -> BOOL {
    let result = std::panic::catch_unwind(|| {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
            let end = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let rect = info.monitorInfo.rcMonitor;
            unsafe { &mut *(parameter.0 as *mut Vec<Display>) }.push(Display {
                device: String::from_utf16_lossy(&info.szDevice[..end]),
                bounds: (rect.left, rect.top, rect.right, rect.bottom),
                primary: info.monitorInfo.dwFlags & 1 != 0,
                handle: monitor,
            });
        }
    });
    BOOL(i32::from(result.is_ok()))
}
pub fn displays() -> Vec<Display> {
    // Stable physical metadata even before the first window sets the DPI mode.
    struct Restore(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
    impl Drop for Restore {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(self.0);
                }
            }
        }
    }
    let _restore = Restore(unsafe {
        windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
    });
    let mut list: Vec<Display> = Vec::new();
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_display),
            LPARAM((&mut list as *mut Vec<Display>) as isize),
        )
    };
    list.sort_by(|a, b| b.primary.cmp(&a.primary).then(a.device.cmp(&b.device)));
    list
}
pub(crate) fn is_capture_overlay(file_name: &str) -> bool {
    ["snippingtool.exe", "screenclippinghost.exe"]
        .iter()
        .any(|name| file_name.eq_ignore_ascii_case(name))
}

/// The executable's file name, or `None` when the process cannot be queried.
pub(crate) fn process_file_name(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buffer = [0u16; 512];
    let mut length = buffer.len() as u32;
    let queried = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    };
    let _ = unsafe { CloseHandle(process) };
    queried.ok()?;
    let path = String::from_utf16_lossy(&buffer[..length as usize]);
    std::path::Path::new(&path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
}

pub fn covers_monitor(window: (i32, i32, i32, i32), monitor: (i32, i32, i32, i32)) -> bool {
    let (l, t, r, b) = window;
    let (ml, mt, mr, mb) = monitor;
    l < r
        && t < b
        && ml < mr
        && mt < mb
        && i64::from(l) <= i64::from(ml) + 1
        && i64::from(t) <= i64::from(mt) + 1
        && i64::from(r) >= i64::from(mr) - 1
        && i64::from(b) >= i64::from(mb) - 1
}

pub fn foreground_fullscreen(monitor: RECT) -> bool {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid()
        || !unsafe { IsWindowVisible(hwnd) }.as_bool()
        || unsafe { IsIconic(hwnd) }.as_bool()
    {
        return false;
    }
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid != std::process::id()
        && crate::window::covers(hwnd, monitor)
        && crate::window::is_fullscreen(hwnd)
}

#[cfg(test)]
mod tests {
    use super::is_capture_overlay;

    #[test]
    fn the_snipping_overlay_is_not_a_fullscreen_app() {
        assert!(is_capture_overlay("SnippingTool.exe"));
        assert!(is_capture_overlay("ScreenClippingHost.exe"));
        assert!(!is_capture_overlay("vlc.exe"));
    }
}
