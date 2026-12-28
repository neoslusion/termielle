//! Zero-polling microphone & camera privacy monitor using Windows `ConsentStore`
//! registry notifications and WASAPI capture sessions (adapted from Smooth).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE, DEVICE_STATE_ACTIVE,
    EDataFlow, ERole, IAudioSessionControl, IAudioSessionControl2, IAudioSessionEvents,
    IAudioSessionEvents_Impl, IAudioSessionManager2, IAudioSessionNotification,
    IAudioSessionNotification_Impl, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, eCapture,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, KEY_READ, REG_NOTIFY_CHANGE_LAST_SET,
    REG_NOTIFY_CHANGE_NAME, RRF_RT_REG_QWORD, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegNotifyChangeKeyValue, RegOpenKeyExW,
};
use windows::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount64};
use windows::Win32::System::Threading::{
    CreateEventW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, SetEvent, WaitForMultipleObjects,
};
use windows::core::{BOOL, ComObject, GUID, HSTRING, Interface, PCWSTR, PWSTR, Ref};

const STORE: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrivacyState {
    pub microphone: Vec<String>,
    pub camera: Vec<String>,
}

impl PrivacyState {
    pub fn is_active(&self) -> bool {
        !self.microphone.is_empty() || !self.camera.is_empty()
    }
}

struct SendHandle(HANDLE);
// SAFETY: Win32 event handles are thread-safe kernel objects.
unsafe impl Send for SendHandle {}

pub struct PrivacyMonitor {
    stop: Arc<AtomicBool>,
    stop_event: SendHandle,
    thread: Option<JoinHandle<()>>,
}

impl PrivacyMonitor {
    pub fn start(on_change: impl Fn(PrivacyState) + Send + 'static) -> Result<Self, String> {
        let stop_event = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|e| format!("failed to create privacy stop event: {e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let ev_raw = stop_event.0 as usize;

        let thread = std::thread::Builder::new()
            .name("termielle-privacy".into())
            .spawn(move || {
                let stop_h = HANDLE(ev_raw as *mut _);
                run_watcher(stop_bg, stop_h, on_change);
            })
            .map_err(|e| {
                unsafe {
                    let _ = CloseHandle(stop_event);
                }
                format!("failed to spawn privacy thread: {e}")
            })?;

        Ok(Self {
            stop,
            stop_event: SendHandle(stop_event),
            thread: Some(thread),
        })
    }
}

impl Drop for PrivacyMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.stop_event.0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        unsafe {
            let _ = CloseHandle(self.stop_event.0);
        }
    }
}

fn run_watcher(stop: Arc<AtomicBool>, stop_event: HANDLE, on_change: impl Fn(PrivacyState)) {
    unsafe {
        let com_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let com_owned = com_hr.is_ok();

        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(STORE),
            None,
            KEY_NOTIFY | KEY_READ,
            &mut key,
        )
        .is_err()
        {
            if com_owned {
                CoUninitialize();
            }
            return;
        }
        let (Ok(reg_event), Ok(mic_event)) = (
            CreateEventW(None, false, false, None),
            CreateEventW(None, false, false, None),
        ) else {
            let _ = RegCloseKey(key);
            if com_owned {
                CoUninitialize();
            }
            return;
        };

        let mic_sig = mic_event.0 as usize;
        let mut ears = CaptureWatcher::new(move || {
            let _ = SetEvent(HANDLE(mic_sig as *mut _));
        })
        .ok();

        let mut last = PrivacyState::default();
        let mut rearm_reg = true;
        while !stop.load(Ordering::Acquire) {
            if rearm_reg
                && RegNotifyChangeKeyValue(
                    key,
                    true,
                    REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET,
                    Some(reg_event),
                    true,
                )
                .is_err()
            {
                break;
            }
            let mut now = PrivacyState {
                microphone: ears
                    .as_mut()
                    .map(CaptureWatcher::recording)
                    .unwrap_or_default(),
                camera: using_store("webcam"),
            };
            // Fallback to ConsentStore for microphone if WASAPI reported none.
            if now.microphone.is_empty() {
                now.microphone = using_store("microphone");
            }
            for list in [&mut now.microphone, &mut now.camera] {
                list.retain(|p| !p.to_ascii_lowercase().contains("\\windows\\system32\\"));
                *list = list.iter().map(|p| parse_app_name(p)).collect();
                list.sort();
                list.dedup();
            }
            if now != last {
                last = now.clone();
                on_change(now);
            }
            let handles = [stop_event, reg_event, mic_event];
            let woke = WaitForMultipleObjects(&handles, false, u32::MAX);
            if woke == WAIT_FAILED || woke == WAIT_OBJECT_0 {
                break;
            }
            rearm_reg = woke.0 == WAIT_OBJECT_0.0 + 1;
        }

        drop(ears);
        let _ = CloseHandle(reg_event);
        let _ = CloseHandle(mic_event);
        let _ = RegCloseKey(key);
        if com_owned {
            CoUninitialize();
        }
    }
}

fn boot_filetime() -> u64 {
    let now = unsafe { GetSystemTimeAsFileTime() };
    let ft = ((now.dwHighDateTime as u64) << 32) | now.dwLowDateTime as u64;
    ft.saturating_sub(unsafe { GetTickCount64() } * 10_000)
}

fn is_session_open(start: Option<u64>, stop: Option<u64>, boot: u64) -> bool {
    start.is_some_and(|v| v > boot) && stop == Some(0)
}

fn reg_u64(subkey: &str, name: &str) -> Option<u64> {
    let mut val = 0u64;
    let mut bytes = size_of::<u64>() as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(subkey),
            &HSTRING::from(name),
            RRF_RT_REG_QWORD,
            None,
            Some((&raw mut val).cast()),
            Some(&mut bytes),
        )
    }
    .is_ok();
    ok.then_some(val)
}

fn enum_subkeys(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut key = HKEY::default();
    if unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            KEY_READ,
            &mut key,
        )
    }
    .is_err()
    {
        return out;
    }
    for i in 0.. {
        let (mut buf, mut len) = ([0u16; 256], 256u32);
        if unsafe {
            RegEnumKeyExW(
                key,
                i,
                Some(PWSTR(buf.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            )
        }
        .is_err()
        {
            break;
        }
        out.push(String::from_utf16_lossy(&buf[..len as usize]));
    }
    unsafe {
        let _ = RegCloseKey(key);
    }
    out
}

fn using_store(kind: &str) -> Vec<String> {
    let boot = boot_filetime();
    let base = format!("{STORE}\\{kind}");
    let active = |p: &str| {
        is_session_open(
            reg_u64(p, "LastUsedTimeStart"),
            reg_u64(p, "LastUsedTimeStop"),
            boot,
        )
    };
    let mut out: Vec<String> = enum_subkeys(&base)
        .into_iter()
        .filter(|c| c != "NonPackaged" && active(&format!("{base}\\{c}")))
        .collect();
    let desktop = format!("{base}\\NonPackaged");
    out.extend(
        enum_subkeys(&desktop)
            .into_iter()
            .filter(|c| active(&format!("{desktop}\\{c}")))
            .map(|c| c.replace('#', "\\")),
    );
    out
}

/// Converts a raw exe path or UWP package family name into a concise display label.
pub fn parse_app_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "App".to_owned();
    }
    if trimmed.contains('\\') || trimmed.contains('/') {
        let file = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
        let stem = file
            .strip_suffix(".exe")
            .or_else(|| file.strip_suffix(".EXE"))
            .unwrap_or(file);
        return if stem.is_empty() {
            file.to_owned()
        } else {
            stem.to_owned()
        };
    }
    // Packaged app family name like `Microsoft.WindowsCamera_8wekyb3d8bbwe`
    let before_hash = trimmed.split('_').next().unwrap_or(trimmed);
    let last_seg = before_hash.rsplit('.').next().unwrap_or(before_hash);
    if last_seg.is_empty() {
        before_hash.to_owned()
    } else {
        last_seg.to_owned()
    }
}

#[windows::core::implement(IMMNotificationClient, IAudioSessionNotification, IAudioSessionEvents)]
struct CaptureListener(Box<dyn Fn() + Send + Sync>);

impl IMMNotificationClient_Impl for CaptureListener_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        (self.0)();
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        (self.0)();
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        (self.0)();
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        _: EDataFlow,
        _: ERole,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        (self.0)();
        Ok(())
    }
    fn OnPropertyValueChanged(
        &self,
        _: &PCWSTR,
        _: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

impl IAudioSessionNotification_Impl for CaptureListener_Impl {
    fn OnSessionCreated(&self, _: Ref<IAudioSessionControl>) -> windows::core::Result<()> {
        (self.0)();
        Ok(())
    }
}

impl IAudioSessionEvents_Impl for CaptureListener_Impl {
    fn OnStateChanged(
        &self,
        _: windows::Win32::Media::Audio::AudioSessionState,
    ) -> windows::core::Result<()> {
        (self.0)();
        Ok(())
    }
    fn OnSessionDisconnected(
        &self,
        _: windows::Win32::Media::Audio::AudioSessionDisconnectReason,
    ) -> windows::core::Result<()> {
        (self.0)();
        Ok(())
    }
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnChannelVolumeChanged(
        &self,
        _: u32,
        _: *const f32,
        _: u32,
        _: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
}

struct CaptureWatcher {
    enumerator: IMMDeviceEnumerator,
    listener: ComObject<CaptureListener>,
    held: Vec<(IAudioSessionManager2, Vec<IAudioSessionControl2>)>,
}

impl CaptureWatcher {
    fn new(changed: impl Fn() + Send + Sync + 'static) -> windows::core::Result<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let listener = ComObject::new(CaptureListener(Box::new(changed)));
        unsafe {
            enumerator.RegisterEndpointNotificationCallback(
                &listener.to_interface::<IMMNotificationClient>(),
            )?;
        }
        Ok(Self {
            enumerator,
            listener,
            held: Vec::new(),
        })
    }

    fn recording(&mut self) -> Vec<String> {
        let on_new: IAudioSessionNotification = self.listener.to_interface();
        let on_state: IAudioSessionEvents = self.listener.to_interface();
        let mut out = Vec::new();
        unsafe {
            for (mgr, controls) in self.held.drain(..) {
                let _ = mgr.UnregisterSessionNotification(&on_new);
                for c in controls {
                    let _ = c.UnregisterAudioSessionNotification(&on_state);
                }
            }
            let Ok(all) = self
                .enumerator
                .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            else {
                return out;
            };
            for i in 0..all.GetCount().unwrap_or(0) {
                let Ok(dev) = all.Item(i) else { continue };
                let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                    continue;
                };
                let _ = mgr.RegisterSessionNotification(&on_new);
                let Ok(list) = mgr.GetSessionEnumerator() else {
                    self.held.push((mgr, Vec::new()));
                    continue;
                };
                let mut kept = Vec::new();
                for j in 0..list.GetCount().unwrap_or(0) {
                    let Ok(ctrl) = list.GetSession(j) else {
                        continue;
                    };
                    let Ok(c2) = ctrl.cast::<IAudioSessionControl2>() else {
                        continue;
                    };
                    let state = c2.GetState().unwrap_or(AudioSessionStateExpired);
                    if state == AudioSessionStateExpired {
                        continue;
                    }
                    let _ = c2.RegisterAudioSessionNotification(&on_state);
                    if state == AudioSessionStateActive
                        && c2.IsSystemSoundsSession().0 != 0
                        && let Ok(pid) = c2.GetProcessId()
                        && pid != 0
                        && let Some(path) = process_path(pid)
                    {
                        out.push(path);
                    }
                    kept.push(c2);
                }
                self.held.push((mgr, kept));
            }
        }
        out
    }
}

impl Drop for CaptureWatcher {
    fn drop(&mut self) {
        let on_new: IAudioSessionNotification = self.listener.to_interface();
        let on_state: IAudioSessionEvents = self.listener.to_interface();
        unsafe {
            for (mgr, controls) in self.held.drain(..) {
                let _ = mgr.UnregisterSessionNotification(&on_new);
                for c in controls {
                    let _ = c.UnregisterAudioSessionNotification(&on_state);
                }
            }
            let _ = self.enumerator.UnregisterEndpointNotificationCallback(
                &self.listener.to_interface::<IMMNotificationClient>(),
            );
        }
    }
}

fn process_path(pid: u32) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_open_ignores_stale_pre_boot_entries() {
        assert!(is_session_open(Some(200), Some(0), 100));
        assert!(!is_session_open(Some(200), Some(300), 100));
        assert!(!is_session_open(Some(50), Some(0), 100));
        assert!(!is_session_open(None, Some(0), 100));
    }

    #[test]
    fn parse_app_name_formats_paths_and_packaged_ids() {
        assert_eq!(
            parse_app_name(r"C:\Program Files\Discord\Discord.exe"),
            "Discord"
        );
        assert_eq!(parse_app_name(r"C:\Tools\obs64.EXE"), "obs64");
        assert_eq!(
            parse_app_name("Microsoft.WindowsCamera_8wekyb3d8bbwe"),
            "WindowsCamera"
        );
        assert_eq!(parse_app_name("Zoom"), "Zoom");
        assert_eq!(parse_app_name(""), "App");
    }
}
