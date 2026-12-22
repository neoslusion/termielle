//! VPN state for Caelestia's `utilities.toasts.vpnChanged` toast. Windows
//! says when a network interface changes; only then are the adapters read,
//! so a quiet network costs nothing.

use windows::Win32::Foundation::{HANDLE, LPARAM, WPARAM};
use windows::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, GAA_FLAG_SKIP_UNICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, NotifyIpInterfaceChange,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Networking::WinSock::AF_UNSPEC;
use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;

/// Posted to the shell thread when an interface changes.
pub(super) const MSG_NET_CHANGED: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 62;

/// `IF_TYPE_PPP`: dial-up style links, which Windows' own VPN client uses.
const IF_TYPE_PPP: u32 = 23;
/// `IF_TYPE_TUNNEL`, which many VPN apps use.
const IF_TYPE_TUNNEL: u32 = 131;

/// Whether an adapter of this type and description is a VPN. Windows' own
/// tunnels for IPv6 transition are not.
fn is_vpn(if_type: u32, description: &str) -> bool {
    let d = description.to_ascii_lowercase();
    if ["teredo", "6to4", "isatap", "ip-https", "loopback"]
        .iter()
        .any(|s| d.contains(s))
    {
        return false;
    }
    if if_type == IF_TYPE_PPP {
        return true;
    }
    let named = [
        "vpn",
        "wireguard",
        "openvpn",
        "tap-windows",
        "wintun",
        "tailscale",
        "zerotier",
        "anyconnect",
        "fortinet",
        "globalprotect",
        "nordlynx",
    ]
    .iter()
    .any(|s| d.contains(s));
    named || (if_type == IF_TYPE_TUNNEL && !d.is_empty())
}

/// The name of the first connected VPN adapter, if any.
pub(super) fn active_vpn() -> Option<String> {
    let flags = GAA_FLAG_SKIP_UNICAST
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    for _ in 0..3 {
        // u64 elements keep the buffer aligned for the adapter records.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let first = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let err = unsafe {
            GetAdaptersAddresses(u32::from(AF_UNSPEC.0), flags, None, Some(first), &mut size)
        };
        if err == 111 {
            // ERROR_BUFFER_OVERFLOW: `size` now holds what is needed.
            continue;
        }
        if err != 0 {
            return None;
        }
        let mut node = first.cast_const();
        while !node.is_null() {
            let a = unsafe { &*node };
            let description = unsafe { a.Description.to_string() }.unwrap_or_default();
            if a.OperStatus == IfOperStatusUp && is_vpn(a.IfType, &description) {
                let name = unsafe { a.FriendlyName.to_string() }.unwrap_or_default();
                return Some(if name.is_empty() { description } else { name });
            }
            node = a.Next;
        }
        return None;
    }
    None
}

/// Live interface-change registration; dropping it stops the events.
pub(super) struct NetWatcher(HANDLE);

impl NetWatcher {
    pub(super) fn start(thread_id: u32) -> Option<Self> {
        unsafe extern "system" fn changed(
            context: *const core::ffi::c_void,
            _: *const MIB_IPINTERFACE_ROW,
            _: MIB_NOTIFICATION_TYPE,
        ) {
            let _ = unsafe {
                PostThreadMessageW(
                    context as usize as u32,
                    MSG_NET_CHANGED,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
        let mut handle = HANDLE::default();
        let err = unsafe {
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(changed),
                Some(thread_id as usize as *const _),
                false,
                &mut handle,
            )
        };
        (err.0 == 0).then_some(Self(handle))
    }
}

impl Drop for NetWatcher {
    fn drop(&mut self) {
        let _ = unsafe { CancelMibChangeNotify2(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `IF_TYPE_PROP_VIRTUAL`, which some VPN apps use.
    const IF_TYPE_PROP_VIRTUAL: u32 = 53;

    #[test]
    fn vpn_adapters_are_told_from_windows_own_tunnels() {
        assert!(is_vpn(IF_TYPE_PPP, "WAN Miniport (IKEv2)"));
        assert!(is_vpn(IF_TYPE_PROP_VIRTUAL, "WireGuard Tunnel"));
        assert!(is_vpn(6, "TAP-Windows Adapter V9"));
        assert!(is_vpn(IF_TYPE_PROP_VIRTUAL, "Tailscale Tunnel"));
        assert!(!is_vpn(IF_TYPE_TUNNEL, "Teredo Tunneling Pseudo-Interface"));
        assert!(!is_vpn(6, "Hyper-V Virtual Ethernet Adapter"));
        assert!(!is_vpn(71, "Intel(R) Wi-Fi 6E AX211 160MHz"));
        assert!(!is_vpn(24, "Software Loopback Interface 1"));
    }
}
