//! Master output volume, shared with the Windows sound controls.

use std::sync::Arc;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    AUDIO_VOLUME_NOTIFICATION_DATA, AudioSessionStateActive, AudioSessionStateExpired,
    DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
    Endpoints::{
        IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
        IAudioMeterInformation,
    },
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, ISimpleAudioVolume, MMDeviceEnumerator,
    eCapture, eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::{Interface, PCWSTR};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeSnapshot {
    pub level: u8,
    pub muted: bool,
}

/// Called from an audio thread when the volume, mute state or default output
/// device changes. Keep it short: post a message and return.
pub type VolumeNotify = Arc<dyn Fn() + Send + Sync>;

#[windows::core::implement(IAudioEndpointVolumeCallback)]
struct VolumeCallback {
    notify: VolumeNotify,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeCallback_Impl {
    fn OnNotify(
        &self,
        _notification: *mut AUDIO_VOLUME_NOTIFICATION_DATA,
    ) -> windows::core::Result<()> {
        (self.notify)();
        Ok(())
    }
}

/// Reports a new default output device, so the owner can call
/// [`watch_volume`] again and follow it.
#[windows::core::implement(IMMNotificationClient)]
struct DeviceCallback {
    notify: VolumeNotify,
    flow: EDataFlow,
}

impl IMMNotificationClient_Impl for DeviceCallback_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == self.flow && role == eConsole {
            (self.notify)();
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Live registration for volume and default-device change events. Dropping
/// it unregisters both.
pub struct VolumeWatcher {
    device_id: String,
    enumerator: IMMDeviceEnumerator,
    endpoint: IAudioEndpointVolume,
    callback: IAudioEndpointVolumeCallback,
    device_callback: IMMNotificationClient,
}

impl Drop for VolumeWatcher {
    fn drop(&mut self) {
        let _ = unsafe { self.endpoint.UnregisterControlChangeNotify(&self.callback) };
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.device_callback)
        };
    }
}

/// Registers `notify` for changes on the current default output device. A
/// no-op when `watcher` already follows that device. The calling thread must
/// keep COM initialized while the watcher lives.
pub fn watch_volume(
    watcher: &mut Option<VolumeWatcher>,
    notify: VolumeNotify,
) -> windows::core::Result<Option<String>> {
    watch_endpoint(watcher, eRender, notify)
}

/// [`watch_volume`] for the default microphone.
pub fn watch_mic(
    watcher: &mut Option<VolumeWatcher>,
    notify: VolumeNotify,
) -> windows::core::Result<Option<String>> {
    watch_endpoint(watcher, eCapture, notify)
}

/// Watches the default device of `flow`. When this moves the watch from
/// another device, returns the new device's name.
fn watch_endpoint(
    watcher: &mut Option<VolumeWatcher>,
    flow: EDataFlow,
    notify: VolumeNotify,
) -> windows::core::Result<Option<String>> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(flow, eConsole)?;
        let id = device.GetId()?;
        let device_id = id.to_string();
        CoTaskMemFree(Some(id.0.cast()));
        let device_id = device_id?;
        if watcher
            .as_ref()
            .is_some_and(|active| active.device_id == device_id)
        {
            return Ok(None);
        }
        let switched = watcher.take().is_some();
        let endpoint = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)?;
        let callback: IAudioEndpointVolumeCallback = VolumeCallback {
            notify: notify.clone(),
        }
        .into();
        endpoint.RegisterControlChangeNotify(&callback)?;
        let device_callback: IMMNotificationClient = DeviceCallback { notify, flow }.into();
        enumerator.RegisterEndpointNotificationCallback(&device_callback)?;
        *watcher = Some(VolumeWatcher {
            device_id,
            enumerator,
            endpoint,
            callback,
            device_callback,
        });
        Ok(switched.then(|| device_name(&device)))
    }
}

/// The name Windows shows for an audio device, such as "Speakers (Realtek)".
fn device_name(device: &windows::Win32::Media::Audio::IMMDevice) -> String {
    // `PKEY_Device_FriendlyName`.
    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    unsafe { device.OpenPropertyStore(windows::Win32::System::Com::STGM_READ) }
        .and_then(|store| unsafe { store.GetValue(&FRIENDLY_NAME) })
        .map(|value| value.to_string())
        .unwrap_or_default()
}

struct Apartment(bool);
impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn with_endpoint<T>(
    f: impl FnOnce(&IAudioEndpointVolume) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    with_endpoint_of(eRender, f)
}

/// Runs `f` on the default output (`eRender`) or microphone (`eCapture`).
fn with_endpoint_of<T>(
    flow: EDataFlow,
    f: impl FnOnce(&IAudioEndpointVolume) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    // RPC_E_CHANGED_MODE means the caller already owns a usable apartment.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let _apartment = Apartment(hr.is_ok());
    if hr.is_err() && hr != windows::Win32::Foundation::RPC_E_CHANGED_MODE {
        hr.ok()?;
    }
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(flow, eConsole)?;
        let endpoint = device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)?;
        f(&endpoint)
    }
}

pub fn try_query_volume() -> windows::core::Result<VolumeSnapshot> {
    with_endpoint(|endpoint| unsafe {
        Ok(VolumeSnapshot {
            level: (endpoint.GetMasterVolumeLevelScalar()? * 100.0).round() as u8,
            muted: endpoint.GetMute()?.as_bool(),
        })
    })
}

/// The default microphone's level and mute state.
pub fn try_query_mic() -> windows::core::Result<VolumeSnapshot> {
    with_endpoint_of(eCapture, |endpoint| unsafe {
        Ok(VolumeSnapshot {
            level: (endpoint.GetMasterVolumeLevelScalar()? * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8,
            muted: endpoint.GetMute()?.as_bool(),
        })
    })
}

/// Whether the default microphone is muted; `None` without one.
pub fn mic_muted() -> Option<bool> {
    with_endpoint_of(eCapture, |endpoint| unsafe {
        Ok(endpoint.GetMute()?.as_bool())
    })
    .ok()
}

pub fn toggle_mic_mute() -> windows::core::Result<()> {
    with_endpoint_of(eCapture, |endpoint| unsafe {
        endpoint.SetMute(!endpoint.GetMute()?.as_bool(), std::ptr::null())
    })
}

pub fn toggle_mute() -> windows::core::Result<()> {
    with_endpoint(|endpoint| unsafe {
        endpoint.SetMute(!endpoint.GetMute()?.as_bool(), std::ptr::null())
    })
}

pub fn set_volume(level: u8) -> windows::core::Result<()> {
    with_endpoint(|endpoint| unsafe {
        endpoint.SetMasterVolumeLevelScalar(f32::from(level.min(100)) / 100.0, std::ptr::null())?;
        if level > 0 {
            endpoint.SetMute(false, std::ptr::null())?;
        }
        Ok(())
    })
}

/// An active audio render (output) device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// A per-app audio playback session on the default output device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioSession {
    pub pid: u32,
    pub exe: String,
    pub label: String,
    pub volume: u8,
    pub muted: bool,
}

#[allow(non_snake_case)]
mod policy {
    use windows::Win32::Media::Audio::{ERole, eCommunications, eConsole, eMultimedia};
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows::core::*;

    const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

    #[windows::core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    unsafe trait IPolicyConfig: IUnknown {
        fn a(&self) -> HRESULT;
        fn b(&self) -> HRESULT;
        fn c(&self) -> HRESULT;
        fn d(&self) -> HRESULT;
        fn e(&self) -> HRESULT;
        fn f(&self) -> HRESULT;
        fn g(&self) -> HRESULT;
        fn h(&self) -> HRESULT;
        fn i(&self) -> HRESULT;
        fn j(&self) -> HRESULT;
        fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
    }

    pub(super) fn set_default_endpoint(id: &str) -> Result<()> {
        unsafe {
            let policy: IPolicyConfig = CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL)?;
            let wide = HSTRING::from(id);
            for role in [eConsole, eMultimedia, eCommunications] {
                policy
                    .SetDefaultEndpoint(PCWSTR(wide.as_ptr()), role)
                    .ok()?;
            }
            Ok(())
        }
    }
}

fn with_enumerator<T>(
    f: impl FnOnce(&IMMDeviceEnumerator) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let _apartment = Apartment(hr.is_ok());
    if hr.is_err() && hr != windows::Win32::Foundation::RPC_E_CHANGED_MODE {
        hr.ok()?;
    }
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    f(&enumerator)
}

fn device_id_string(device: &IMMDevice) -> windows::core::Result<String> {
    unsafe {
        let id = device.GetId()?;
        let parsed = id.to_string();
        CoTaskMemFree(Some(id.0.cast()));
        Ok(parsed?)
    }
}

/// Lists active output devices with the current default marked.
pub fn list_output_devices() -> Vec<AudioDevice> {
    with_enumerator(|enumerator| unsafe {
        let default_id = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .ok()
            .and_then(|d| device_id_string(&d).ok())
            .unwrap_or_default();
        let collection = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let count = collection.GetCount()?;
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(device) = collection.Item(i) else {
                continue;
            };
            let Ok(id) = device_id_string(&device) else {
                continue;
            };
            let name = device_name(&device);
            let is_default = id == default_id;
            out.push(AudioDevice {
                id,
                name,
                is_default,
            });
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// Switches the default Windows audio output device across all roles.
pub fn set_default_output_device(id: &str) -> Result<(), String> {
    with_enumerator(|_enumerator| policy::set_default_endpoint(id))
        .map_err(|e| format!("failed to switch audio device: {e}"))
}

fn session_label(exe: &str) -> String {
    let stem = exe
        .strip_suffix(".exe")
        .or_else(|| exe.strip_suffix(".EXE"))
        .unwrap_or(exe);
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "App".to_owned(),
    }
}

fn session_controls(
    device: &IMMDevice,
) -> windows::core::Result<Vec<(IAudioSessionControl2, ISimpleAudioVolume, u32, String)>> {
    unsafe {
        let mgr: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let list = mgr.GetSessionEnumerator()?;
        let count = list.GetCount()?;
        let mut out = Vec::new();
        for i in 0..count {
            let Ok(ctrl) = list.GetSession(i) else {
                continue;
            };
            let Ok(c2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            if c2.GetState().unwrap_or(AudioSessionStateExpired) == AudioSessionStateExpired {
                continue;
            }
            if c2.IsSystemSoundsSession().0 == 0 {
                continue;
            }
            let pid = c2.GetProcessId().unwrap_or(0);
            if pid == 0 {
                continue;
            }
            let Some(exe) = crate::win_util::process_basename(pid) else {
                continue;
            };
            let Ok(vol) = c2.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            out.push((c2, vol, pid, exe));
        }
        Ok(out)
    }
}

/// Lists active per-app playback sessions merged by executable name.
pub fn list_audio_sessions() -> Vec<AudioSession> {
    with_enumerator(|enumerator| unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let controls = session_controls(&device)?;
        let mut out: Vec<(AudioSession, bool)> = Vec::new();
        for (c2, vol, pid, exe) in controls {
            let level = (vol.GetMasterVolume().unwrap_or(1.0) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u8;
            let muted = vol.GetMute().is_ok_and(|m| m.as_bool());
            let active = c2.GetState().is_ok_and(|s| s == AudioSessionStateActive);
            if let Some((existing, was_active)) = out
                .iter_mut()
                .find(|(s, _)| s.exe.eq_ignore_ascii_case(&exe))
            {
                *was_active |= active;
                if active {
                    existing.volume = level;
                    existing.muted = muted;
                }
            } else {
                let label = session_label(&exe);
                out.push((
                    AudioSession {
                        pid,
                        exe,
                        label,
                        volume: level,
                        muted,
                    },
                    active,
                ));
            }
        }
        out.sort_by(|(a, aa), (b, ba)| {
            ba.cmp(aa)
                .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
        });
        Ok(out.into_iter().map(|(s, _)| s).collect())
    })
    .unwrap_or_default()
}

/// Sets volume (`0..=100`) on all sessions belonging to `exe`.
pub fn set_session_volume(exe: &str, level: u8) -> Result<(), String> {
    with_enumerator(|enumerator| unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let scalar = f32::from(level.min(100)) / 100.0;
        for (_, vol, _, name) in session_controls(&device)? {
            if name.eq_ignore_ascii_case(exe) {
                vol.SetMasterVolume(scalar, std::ptr::null())?;
                if level > 0 {
                    let _ = vol.SetMute(false, std::ptr::null());
                }
            }
        }
        Ok(())
    })
    .map_err(|e| format!("failed to set session volume: {e}"))
}

/// Toggles mute on all sessions belonging to `exe`.
pub fn toggle_session_mute(exe: &str) -> Result<(), String> {
    with_enumerator(|enumerator| unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let mut target_mute = None;
        for (_, vol, _, name) in session_controls(&device)? {
            if name.eq_ignore_ascii_case(exe) {
                let next =
                    *target_mute.get_or_insert_with(|| !vol.GetMute().is_ok_and(|m| m.as_bool()));
                vol.SetMute(next, std::ptr::null())?;
            }
        }
        Ok(())
    })
    .map_err(|e| format!("failed to toggle session mute: {e}"))
}

/// Samples the instantaneous peak output level (`0.0..=1.0`) from the default
/// render device without allocating a loopback capture stream.
pub fn output_peak_level() -> Option<f32> {
    with_enumerator(|enumerator| unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let meter = device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)?;
        let peak = meter.GetPeakValue()?;
        Ok(peak.clamp(0.0, 1.0))
    })
    .ok()
}

/// Cached `IAudioMeterInformation` handle for repeated peak sampling on a
/// single COM-initialized thread without recreating `IMMDeviceEnumerator`.
#[derive(Default)]
pub struct PeakMeter {
    meter: Option<IAudioMeterInformation>,
}

impl PeakMeter {
    pub fn new() -> Self {
        Self { meter: None }
    }

    pub fn peak(&mut self) -> Option<f32> {
        if let Some(meter) = self.meter.as_ref() {
            if let Ok(peak) = unsafe { meter.GetPeakValue() } {
                return Some(peak.clamp(0.0, 1.0));
            }
            self.meter = None;
        }
        let meter: IAudioMeterInformation = with_enumerator(|enumerator| unsafe {
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
            device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None)
        })
        .ok()?;
        let peak = unsafe { meter.GetPeakValue() }.ok()?;
        self.meter = Some(meter);
        Some(peak.clamp(0.0, 1.0))
    }

    pub fn reset(&mut self) {
        self.meter = None;
    }
}
