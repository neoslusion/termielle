//! Screen brightness for Caelestia's brightness binds and slider: the laptop
//! panel through WMI, external monitors through DDC/CI. Both can take tens
//! of milliseconds, so callers run these off the shell thread.

use windows::Win32::Devices::Display::{
    DestroyPhysicalMonitors, GetMonitorBrightness, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, PHYSICAL_MONITOR, SetMonitorBrightness,
};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoSetProxyBlanket, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Variant::{VARIANT, VT_I4, VT_UI1};
use windows::Win32::System::Wmi::{
    IEnumWbemClassObject, IWbemClassObject, IWbemLocator, IWbemServices, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE, WBEM_INFINITE, WbemLocator,
};
use windows::core::{BOOL, BSTR, PCWSTR, w};

use crate::apartment::Apartment;

/// RPC_C_AUTHN_WINNT / RPC_C_AUTHZ_NONE.
const AUTHN_WINNT: u32 = 10;
const AUTHZ_NONE: u32 = 0;

/// The laptop panel's brightness interface, when this PC has one.
struct Panel {
    services: IWbemServices,
}

impl Panel {
    fn open() -> Option<Self> {
        let locator: IWbemLocator =
            unsafe { CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) }.ok()?;
        let empty = BSTR::new();
        let services = unsafe {
            locator.ConnectServer(
                &BSTR::from(r"root\WMI"),
                &empty,
                &empty,
                &empty,
                0,
                &empty,
                None,
            )
        }
        .ok()?;
        impersonate(&services)?;
        Some(Self { services })
    }

    fn first(&self, class: &str) -> Option<IWbemClassObject> {
        let flags =
            WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0);
        let query = BSTR::from(format!("SELECT * FROM {class}"));
        let rows: IEnumWbemClassObject = unsafe {
            self.services
                .ExecQuery(&BSTR::from("WQL"), &query, flags, None)
        }
        .ok()?;
        // The result list is a proxy of its own and needs the same setting.
        impersonate(&rows)?;
        let mut row = [None];
        let mut got = 0u32;
        let _ = unsafe { rows.Next(WBEM_INFINITE, &mut row, &raw mut got) };
        row[0].take().filter(|_| got == 1)
    }

    fn get(&self) -> Option<u8> {
        let row = self.first("WmiMonitorBrightness")?;
        let mut value = VARIANT::default();
        unsafe { row.Get(w!("CurrentBrightness"), 0, &raw mut value, None, None) }.ok()?;
        // A uint8 property comes back as VT_UI1.
        (value.vt() == VT_UI1).then(|| unsafe { value.Anonymous.Anonymous.Anonymous.bVal })
    }

    fn set(&self, percent: u8) -> Option<()> {
        let instance = self.first("WmiMonitorBrightnessMethods")?;
        let mut path = VARIANT::default();
        unsafe { instance.Get(w!("__PATH"), 0, &raw mut path, None, None) }.ok()?;
        let path = BSTR::try_from(&path).ok()?;
        let class = self.first_class("WmiMonitorBrightnessMethods")?;
        let mut params = None;
        unsafe {
            class.GetMethod(
                w!("WmiSetBrightness"),
                0,
                &raw mut params,
                std::ptr::null_mut(),
            )
        }
        .ok()?;
        let params = unsafe { params?.SpawnInstance(0) }.ok()?;
        let timeout = int_variant(VT_I4, 0);
        let level = int_variant(VT_UI1, i32::from(percent));
        unsafe {
            params.Put(w!("Timeout"), 0, &raw const timeout, 0).ok()?;
            params.Put(w!("Brightness"), 0, &raw const level, 0).ok()?;
            self.services
                .ExecMethod(
                    &path,
                    &BSTR::from("WmiSetBrightness"),
                    WBEM_GENERIC_FLAG_TYPE(0),
                    None,
                    &params,
                    None,
                    None,
                )
                .ok()?;
        }
        Some(())
    }

    fn first_class(&self, class: &str) -> Option<IWbemClassObject> {
        let mut out = None;
        unsafe {
            self.services
                .GetObject(
                    &BSTR::from(class),
                    WBEM_GENERIC_FLAG_TYPE(0),
                    None,
                    Some(&raw mut out),
                    None,
                )
                .ok()?;
        }
        out
    }
}

/// Lets WMI act for this user; without it every call is "access denied",
/// since the process never sets a COM security default.
fn impersonate<T: windows::core::Interface>(proxy: &T) -> Option<()> {
    let proxy: windows::core::IUnknown = proxy.cast().ok()?;
    unsafe {
        CoSetProxyBlanket(
            &proxy,
            AUTHN_WINNT,
            AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
    }
    .ok()
}

/// A small-integer VARIANT, which the `windows` crate has no constructor for.
fn int_variant(vt: windows::Win32::System::Variant::VARENUM, value: i32) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let inner = &mut v.Anonymous.Anonymous;
        inner.vt = vt;
        if vt == VT_UI1 {
            inner.Anonymous.bVal = value.clamp(0, 255) as u8;
        } else {
            inner.Anonymous.lVal = value;
        }
    }
    v
}

/// External monitors that answer DDC/CI, as handles freed on drop.
struct Externals(Vec<PHYSICAL_MONITOR>);

impl Externals {
    fn open() -> Self {
        unsafe extern "system" fn collect(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
            let list = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
            list.push(m);
            BOOL(1)
        }
        let mut monitors: Vec<HMONITOR> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(collect),
                LPARAM((&raw mut monitors) as isize),
            );
        }
        let mut out = Vec::new();
        for m in monitors {
            let mut n = 0u32;
            if unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(m, &raw mut n) }.is_err() || n == 0
            {
                continue;
            }
            let mut list = vec![PHYSICAL_MONITOR::default(); n as usize];
            if unsafe { GetPhysicalMonitorsFromHMONITOR(m, &mut list) }.is_ok() {
                out.extend(list);
            }
        }
        Self(out)
    }

    /// (min, current, max) of each monitor that reports it.
    fn levels(&self) -> Vec<(usize, u32, u32, u32)> {
        self.0
            .iter()
            .enumerate()
            .filter_map(|(i, m)| {
                let (mut lo, mut cur, mut hi) = (0, 0, 0);
                let ok = unsafe {
                    GetMonitorBrightness(m.hPhysicalMonitor, &raw mut lo, &raw mut cur, &raw mut hi)
                } != 0;
                (ok && hi > lo).then_some((i, lo, cur, hi))
            })
            .collect()
    }
}

impl Drop for Externals {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            unsafe {
                let _ = DestroyPhysicalMonitors(&self.0);
            }
        }
    }
}

fn to_percent(lo: u32, cur: u32, hi: u32) -> u8 {
    (((cur.clamp(lo, hi) - lo) * 100 + (hi - lo) / 2) / (hi - lo)) as u8
}

fn from_percent(lo: u32, hi: u32, percent: u8) -> u32 {
    lo + ((hi - lo) * u32::from(percent.min(100)) + 50) / 100
}

/// Current brightness in percent: the laptop panel, else the first
/// external monitor that answers.
pub(crate) fn get() -> Option<u8> {
    let _com = Apartment::new(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED).ok();
    if let Some(level) = Panel::open().and_then(|p| p.get()) {
        return Some(level);
    }
    let ext = Externals::open();
    ext.levels()
        .first()
        .map(|&(_, lo, cur, hi)| to_percent(lo, cur, hi))
}

/// Sets every screen that can change to `percent`; false when none could.
pub(crate) fn set(percent: u8) -> bool {
    let _com = Apartment::new(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED).ok();
    let percent = percent.min(100);
    let mut done = Panel::open().and_then(|p| p.set(percent)).is_some();
    let ext = Externals::open();
    for (i, lo, _, hi) in ext.levels() {
        done |= unsafe {
            SetMonitorBrightness(ext.0[i].hPhysicalMonitor, from_percent(lo, hi, percent))
        } != 0;
    }
    done
}

/// Moves brightness by `delta` percent; returns the new level.
pub(crate) fn step(delta: i8) -> Option<u8> {
    let next = (i16::from(get()?) + i16::from(delta)).clamp(0, 100) as u8;
    set(next).then_some(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_monitor_ranges_to_percent_and_back() {
        assert_eq!(to_percent(0, 50, 100), 50);
        assert_eq!(to_percent(10, 10, 110), 0);
        assert_eq!(to_percent(10, 110, 110), 100);
        assert_eq!(to_percent(0, 200, 100), 100, "out-of-range readings clamp");
        assert_eq!(from_percent(10, 110, 50), 60);
        assert_eq!(from_percent(0, 255, 100), 255);
        for p in [0u8, 17, 50, 99, 100] {
            assert_eq!(to_percent(0, from_percent(0, 255, p), 255), p);
        }
    }
}
