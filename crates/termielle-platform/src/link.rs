//! How the PC reaches the network (Wi-Fi, LAN or not at all), for the bar's
//! network icon. A helper thread sleeps until Windows reports a change.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use windows::Networking::Connectivity::{
    ConnectionProfile, NetworkInformation, NetworkStatusChangedEventHandler,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::WiFi::{
    L2_NOTIFICATION_DATA, WLAN_NOTIFICATION_SOURCE_MSM, WlanCloseHandle, WlanOpenHandle,
    WlanRegisterNotification, wlan_notification_msm_signal_quality_change,
};
use windows::Win32::System::WinRT::RO_INIT_MULTITHREADED;

const IF_TYPE_ETHERNET: u32 = 6;
const IF_TYPE_WIFI: u32 = 71;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkLink {
    /// Signal bars, 0..=5 as Windows counts them.
    Wifi(u8),
    Lan,
    Offline,
    /// Not read yet, or a link of another kind (mobile data, some VPNs).
    #[default]
    Other,
}

impl NetworkLink {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Wifi(_) => "Wi-Fi",
            Self::Lan => "LAN",
            Self::Offline => "Not connected",
            Self::Other => "Other",
        }
    }

    fn of(profile: &ConnectionProfile) -> windows::core::Result<Self> {
        Ok(match profile.NetworkAdapter()?.IanaInterfaceType()? {
            // Without a reading, Wi-Fi at full strength beats an unknown link.
            IF_TYPE_WIFI => Self::Wifi(
                profile
                    .GetSignalBars()
                    .and_then(|bars| bars.Value())
                    .unwrap_or(5),
            ),
            IF_TYPE_ETHERNET => Self::Lan,
            _ => Self::Other,
        })
    }
}

/// Reads the link in use now. The caller holds a WinRT apartment.
pub fn query_link() -> NetworkLink {
    match NetworkInformation::GetInternetConnectionProfile() {
        Ok(profile) => NetworkLink::of(&profile).unwrap_or_default(),
        // Windows returned no profile, which is not a failed call.
        Err(error) if error.code().is_ok() => NetworkLink::Offline,
        Err(_) => NetworkLink::Other,
    }
}

enum Event {
    Changed,
    Stop,
}

/// Follows the link until dropped.
pub struct LinkWatcher {
    link: Arc<Mutex<NetworkLink>>,
    events: Sender<Event>,
}

impl LinkWatcher {
    /// `on_change` runs on the helper thread after [`Self::link`] changes.
    pub fn start(on_change: impl Fn() + Send + 'static) -> std::io::Result<Self> {
        let link = Arc::new(Mutex::new(NetworkLink::default()));
        let (events, inbox) = mpsc::channel();
        let (slot, tx) = (Arc::clone(&link), events.clone());
        std::thread::Builder::new()
            .name("termielle-link".into())
            .spawn(move || {
                // Declared first: the registrations below must go before it.
                let _apartment = match crate::apartment::Apartment::new(RO_INIT_MULTITHREADED) {
                    Ok(apartment) => apartment,
                    Err(error) => return eprintln!("network link unavailable: {error}"),
                };
                let status_tx = tx.clone();
                let status = NetworkInformation::NetworkStatusChanged(
                    &NetworkStatusChangedEventHandler::new(move |_| {
                        let _ = status_tx.send(Event::Changed);
                        Ok(())
                    }),
                );
                if let Err(error) = &status {
                    eprintln!("network change events unavailable: {error}");
                }
                // None on a PC without Wi-Fi.
                let _signal = SignalEvents::start(tx);
                loop {
                    let now = query_link();
                    if let Ok(mut link) = slot.lock()
                        && *link != now
                    {
                        *link = now;
                        drop(link);
                        on_change();
                    }
                    if !matches!(inbox.recv(), Ok(Event::Changed)) {
                        break;
                    }
                    // One change arrives as a burst of events.
                    if inbox.try_iter().any(|e| matches!(e, Event::Stop)) {
                        break;
                    }
                }
                if let Ok(cookie) = status {
                    let _ = NetworkInformation::RemoveNetworkStatusChanged(cookie);
                }
            })?;
        Ok(Self { link, events })
    }

    pub fn link(&self) -> NetworkLink {
        self.link.lock().map(|link| *link).unwrap_or_default()
    }
}

impl Drop for LinkWatcher {
    fn drop(&mut self) {
        let _ = self.events.send(Event::Stop);
    }
}

struct SignalContext {
    events: Sender<Event>,
    /// Signal quality in tenths when last reported.
    step: AtomicU8,
}

/// Wi-Fi signal strength events, which the status event above leaves out.
struct SignalEvents {
    client: HANDLE,
    _context: Box<SignalContext>,
}

impl SignalEvents {
    fn start(events: Sender<Event>) -> Option<Self> {
        unsafe extern "system" fn changed(
            data: *mut L2_NOTIFICATION_DATA,
            context: *mut core::ffi::c_void,
        ) {
            // SAFETY: Windows passes a valid record, and the context lives
            // until WlanCloseHandle has waited for running callbacks.
            let (data, context) = unsafe { (&*data, &*context.cast::<SignalContext>()) };
            if data.NotificationCode != wlan_notification_msm_signal_quality_change.0 as u32
                || data.pData.is_null()
                || (data.dwDataSize as usize) < size_of::<u32>()
            {
                return;
            }
            // SAFETY: this code carries the 0..=100 quality as a u32.
            let quality = unsafe { data.pData.cast::<u32>().read_unaligned() };
            let step = (quality.min(100) / 10) as u8;
            if context.step.swap(step, Ordering::Relaxed) != step {
                let _ = context.events.send(Event::Changed);
            }
        }
        let (mut version, mut client) = (0u32, HANDLE::default());
        if unsafe { WlanOpenHandle(2, None, &raw mut version, &raw mut client) } != 0 {
            return None;
        }
        let this = Self {
            client,
            _context: Box::new(SignalContext {
                events,
                step: AtomicU8::new(u8::MAX),
            }),
        };
        let status = unsafe {
            WlanRegisterNotification(
                client,
                WLAN_NOTIFICATION_SOURCE_MSM,
                true,
                Some(changed),
                Some((&raw const *this._context).cast()),
                None,
                None,
            )
        };
        if status != 0 {
            eprintln!("Wi-Fi signal events unavailable: error {status}");
            return None;
        }
        Some(this)
    }
}

impl Drop for SignalEvents {
    fn drop(&mut self) {
        unsafe {
            let _ = WlanCloseHandle(self.client, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_reports_the_link_windows_uses() {
        let (tx, rx) = mpsc::channel();
        let watcher = LinkWatcher::start(move || {
            let _ = tx.send(());
        })
        .expect("watcher thread");
        let _apartment = crate::apartment::Apartment::new(RO_INIT_MULTITHREADED).unwrap();
        let now = query_link();
        if now != NetworkLink::Other {
            rx.recv_timeout(std::time::Duration::from_secs(10))
                .expect("first read");
        }
        // Signal bars may move between the two reads.
        assert_eq!(watcher.link().label(), now.label());
    }
}
