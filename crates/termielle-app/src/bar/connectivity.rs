use std::time::Duration;
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Networking::Connectivity::{NetworkConnectivityLevel, NetworkInformation};
use windows::Win32::System::WinRT::RO_INIT_SINGLETHREADED;
use windows_future::AsyncStatus;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkState {
    Online,
    Limited,
    Offline,
    #[default]
    Unknown,
}

impl NetworkState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Online => "Online",
            Self::Limited => "Limited",
            Self::Offline => "Offline",
            Self::Unknown => "Settings",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BluetoothState {
    On,
    Off,
    Disabled,
    #[default]
    Unknown,
}

impl BluetoothState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::On => "On",
            Self::Off => "Off",
            Self::Disabled => "Disabled",
            Self::Unknown => "Settings",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectivitySnapshot {
    pub network: NetworkState,
    pub bluetooth: BluetoothState,
    /// Windows notification toasts are enabled. The bar's Focus tile mirrors
    /// the Do not disturb switch: off means notifications are held.
    pub focus: bool,
}

impl Default for ConnectivitySnapshot {
    fn default() -> Self {
        Self {
            network: NetworkState::Unknown,
            bluetooth: BluetoothState::Unknown,
            // Unknown must not present as "Focus on": toasts are enabled by
            // default on Windows, so that is the honest fallback.
            focus: true,
        }
    }
}

pub fn query_connectivity() -> ConnectivitySnapshot {
    let Ok(_apartment) = crate::apartment::Apartment::new(RO_INIT_SINGLETHREADED) else {
        return ConnectivitySnapshot::default();
    };
    let network = match NetworkInformation::GetInternetConnectionProfile() {
        Ok(profile) if windows::core::Interface::as_raw(&profile).is_null() => {
            NetworkState::Offline
        }
        Ok(profile) => match profile.GetNetworkConnectivityLevel() {
            Ok(NetworkConnectivityLevel::InternetAccess) => NetworkState::Online,
            Ok(NetworkConnectivityLevel::ConstrainedInternetAccess)
            | Ok(NetworkConnectivityLevel::LocalAccess) => NetworkState::Limited,
            Ok(NetworkConnectivityLevel::None) => NetworkState::Offline,
            _ => NetworkState::Unknown,
        },
        Err(_) => NetworkState::Unknown,
    };
    let bluetooth = list_radios()
        .and_then(|radios| {
            radios.into_iter().find_map(|radio| {
                (radio.Kind().ok()? == RadioKind::Bluetooth).then(|| match radio.State().ok() {
                    Some(RadioState::On) => BluetoothState::On,
                    Some(RadioState::Off) => BluetoothState::Off,
                    Some(RadioState::Disabled) => BluetoothState::Disabled,
                    _ => BluetoothState::Unknown,
                })
            })
        })
        .unwrap_or(BluetoothState::Unknown);
    ConnectivitySnapshot {
        network,
        bluetooth,
        focus: focus_enabled(),
    }
}

/// The name of the network that reaches the internet (a Wi-Fi network's
/// SSID, or the Ethernet profile name), if there is one.
pub fn internet_profile_name() -> Option<String> {
    let _apartment = crate::apartment::Apartment::new(RO_INIT_SINGLETHREADED).ok()?;
    let profile = NetworkInformation::GetInternetConnectionProfile().ok()?;
    if windows::core::Interface::as_raw(&profile).is_null() {
        return None;
    }
    let name = profile.ProfileName().ok()?.to_string();
    (!name.is_empty()).then_some(name)
}

/// Whether Windows is currently allowed to raise notification toasts.
pub fn focus_enabled() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;
    let mut value: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Notifications\\Settings"),
            w!("NOC_GLOBAL_SETTING_TOASTS_ENABLED"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    status.is_err() || value == 1
}

/// The device's radios, waiting up to a second; the caller holds a WinRT
/// apartment.
fn list_radios() -> Option<Vec<Radio>> {
    let operation = Radio::GetRadiosAsync().ok()?;
    for _ in 0..40 {
        match operation.Status().ok()? {
            AsyncStatus::Completed => {
                return operation.GetResults().ok().map(|r| r.into_iter().collect());
            }
            AsyncStatus::Canceled | AsyncStatus::Error => return None,
            _ => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    None
}

/// Whether the `kind` radio is on; `None` when there is none. Blocks, so call
/// it off the UI thread.
pub fn radio_on(kind: RadioKind) -> Option<bool> {
    let _apartment = crate::apartment::Apartment::new(RO_INIT_SINGLETHREADED).ok()?;
    let radio = list_radios()?
        .into_iter()
        .find(|radio| radio.Kind().ok() == Some(kind))?;
    Some(radio.State().ok()? == RadioState::On)
}

/// Flips one radio (Wi-Fi or Bluetooth). Runs on its own thread from the
/// shell action so the shell never blocks on the radio stack.
pub fn toggle_radio(kind: RadioKind) -> Result<(), String> {
    let _apartment = crate::apartment::Apartment::new(RO_INIT_SINGLETHREADED)
        .map_err(|error| format!("radio apartment: {error}"))?;
    let radio = list_radios()
        .and_then(|radios| {
            radios
                .into_iter()
                .find(|radio| radio.Kind().ok() == Some(kind))
        })
        .ok_or_else(|| "radio not found".to_string())?;
    let target = match radio.State().ok() {
        Some(RadioState::On) => RadioState::Off,
        _ => RadioState::On,
    };
    let operation = radio
        .SetStateAsync(target)
        .map_err(|error| error.message().to_string())?;
    for _ in 0..40 {
        match operation
            .Status()
            .map_err(|error| error.message().to_string())?
        {
            AsyncStatus::Completed => return Ok(()),
            AsyncStatus::Canceled | AsyncStatus::Error => {
                return Err("radio toggle failed".into());
            }
            _ => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    Err("radio toggle timed out".into())
}
