//! Wi-Fi networks for the network pop-out, through the Windows WLAN API.
//!
//! The list comes from Windows' last scan (no new scan is started, so the
//! radio is not kept busy). Networks with a saved profile connect directly;
//! others need a password, which the Windows network flyout asks for.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::WiFi::{
    WLAN_AVAILABLE_NETWORK, WLAN_AVAILABLE_NETWORK_CONNECTED, WLAN_AVAILABLE_NETWORK_HAS_PROFILE,
    WLAN_AVAILABLE_NETWORK_LIST, WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO_LIST,
    WlanCloseHandle, WlanConnect, WlanEnumInterfaces, WlanFreeMemory, WlanGetAvailableNetworkList,
    WlanOpenHandle, dot11_BSS_type_any, wlan_connection_mode_profile,
};
use windows::core::{GUID, PCWSTR};

/// One network in range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WifiNetwork {
    pub(crate) ssid: String,
    /// 0..=100.
    pub(crate) signal: u8,
    pub(crate) connected: bool,
    /// Windows has a saved profile, so it connects without a password.
    pub(crate) profile: Option<String>,
    pub(crate) secured: bool,
    interface: GUID,
}

/// A WLAN client handle, closed on drop.
struct Client(HANDLE);

impl Client {
    fn open() -> Option<Self> {
        let mut version = 0u32;
        let mut handle = HANDLE::default();
        let status = unsafe { WlanOpenHandle(2, None, &raw mut version, &raw mut handle) };
        (status == 0).then_some(Self(handle))
    }

    fn interfaces(&self) -> Vec<GUID> {
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        if unsafe { WlanEnumInterfaces(self.0, None, &raw mut list) } != 0 || list.is_null() {
            return Vec::new();
        }
        let guids = unsafe {
            let count = (*list).dwNumberOfItems as usize;
            let first = (&raw const (*list).InterfaceInfo)
                .cast::<windows::Win32::NetworkManagement::WiFi::WLAN_INTERFACE_INFO>();
            (0..count).map(|i| (*first.add(i)).InterfaceGuid).collect()
        };
        unsafe { WlanFreeMemory(list.cast()) };
        guids
    }

    fn networks(&self, interface: GUID) -> Vec<WlanEntry> {
        let mut list: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
        let status = unsafe {
            WlanGetAvailableNetworkList(self.0, &raw const interface, 0, None, &raw mut list)
        };
        if status != 0 || list.is_null() {
            return Vec::new();
        }
        let entries = unsafe {
            let count = (*list).dwNumberOfItems as usize;
            let first = (&raw const (*list).Network).cast::<WLAN_AVAILABLE_NETWORK>();
            (0..count)
                .map(|i| WlanEntry::from_raw(&*first.add(i), interface))
                .collect()
        };
        unsafe { WlanFreeMemory(list.cast()) };
        entries
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        unsafe {
            let _ = WlanCloseHandle(self.0, None);
        }
    }
}

/// One raw list entry; Windows lists a network once per saved profile too.
#[derive(Clone, Debug)]
struct WlanEntry {
    ssid: String,
    signal: u8,
    connected: bool,
    profile: Option<String>,
    secured: bool,
    interface: GUID,
}

impl WlanEntry {
    fn from_raw(n: &WLAN_AVAILABLE_NETWORK, interface: GUID) -> Self {
        let len = (n.dot11Ssid.uSSIDLength as usize).min(n.dot11Ssid.ucSSID.len());
        let ssid = String::from_utf8_lossy(&n.dot11Ssid.ucSSID[..len]).into_owned();
        let profile_len = n.strProfileName.iter().position(|&c| c == 0).unwrap_or(0);
        let profile = (n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE != 0 && profile_len > 0)
            .then(|| String::from_utf16_lossy(&n.strProfileName[..profile_len]));
        Self {
            ssid,
            signal: n.wlanSignalQuality.min(100) as u8,
            connected: n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0,
            profile,
            secured: n.bSecurityEnabled.as_bool(),
            interface,
        }
    }
}

/// One row per network name: connected first, then by signal strength.
/// Hidden networks (no name) are left out.
fn merge(entries: Vec<WlanEntry>) -> Vec<WifiNetwork> {
    let mut out: Vec<WifiNetwork> = Vec::new();
    for e in entries.into_iter().filter(|e| !e.ssid.is_empty()) {
        match out.iter_mut().find(|n| n.ssid == e.ssid) {
            Some(n) => {
                n.signal = n.signal.max(e.signal);
                n.connected |= e.connected;
                n.secured |= e.secured;
                if n.profile.is_none() {
                    n.profile = e.profile;
                }
            }
            None => out.push(WifiNetwork {
                ssid: e.ssid,
                signal: e.signal,
                connected: e.connected,
                profile: e.profile,
                secured: e.secured,
                interface: e.interface,
            }),
        }
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then(b.signal.cmp(&a.signal)));
    out
}

/// Networks in range from Windows' last scan; empty without Wi-Fi.
pub(crate) fn list_networks() -> Vec<WifiNetwork> {
    let Some(client) = Client::open() else {
        return Vec::new();
    };
    let entries = client
        .interfaces()
        .into_iter()
        .flat_map(|guid| client.networks(guid))
        .collect();
    merge(entries)
}

/// Connects to a network with a saved profile.
pub(crate) fn connect(network: &WifiNetwork) -> Result<(), String> {
    let profile = network
        .profile
        .as_deref()
        .ok_or_else(|| "no saved profile".to_owned())?;
    let client = Client::open().ok_or_else(|| "Wi-Fi unavailable".to_owned())?;
    let wide = crate::win_util::encode_wide(profile);
    let params = WLAN_CONNECTION_PARAMETERS {
        wlanConnectionMode: wlan_connection_mode_profile,
        strProfile: PCWSTR(wide.as_ptr()),
        pDot11Ssid: std::ptr::null_mut(),
        pDesiredBssidList: std::ptr::null_mut(),
        dot11BssType: dot11_BSS_type_any,
        dwFlags: 0,
    };
    let status = unsafe {
        WlanConnect(
            client.0,
            &raw const network.interface,
            &raw const params,
            None,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(format!("connect failed ({status})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ssid: &str, signal: u8, connected: bool, profile: Option<&str>) -> WlanEntry {
        WlanEntry {
            ssid: ssid.to_owned(),
            signal,
            connected,
            profile: profile.map(str::to_owned),
            secured: true,
            interface: GUID::zeroed(),
        }
    }

    #[test]
    fn merges_duplicates_and_puts_connected_first() {
        let list = merge(vec![
            entry("Cafe", 80, false, None),
            entry("Home", 40, false, None),
            entry("Home", 45, true, Some("Home")),
            entry("", 99, false, None),
        ]);
        let names: Vec<&str> = list.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(names, ["Home", "Cafe"]);
        assert_eq!(list[0].signal, 45);
        assert!(list[0].connected);
        assert_eq!(list[0].profile.as_deref(), Some("Home"));
    }
}
