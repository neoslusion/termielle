//! Master output volume, shared with the Windows sound controls.

use std::sync::Arc;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, EDataFlow, ERole,
    Endpoints::{
        IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
    },
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    eCapture, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::core::PCWSTR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeSnapshot {
    pub level: u8,
    pub muted: bool,
}

/// Called from an audio thread when the volume, mute state or default output
/// device changes. Keep it short: post a message and return.
pub(crate) type VolumeNotify = Arc<dyn Fn() + Send + Sync>;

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
pub(crate) struct VolumeWatcher {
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
pub(crate) fn watch_volume(
    watcher: &mut Option<VolumeWatcher>,
    notify: VolumeNotify,
) -> windows::core::Result<Option<String>> {
    watch_endpoint(watcher, eRender, notify)
}

/// [`watch_volume`] for the default microphone.
pub(crate) fn watch_mic(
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
