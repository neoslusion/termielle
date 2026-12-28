//! Windows actions the shell hands off: power, lock and Settings pages.

use windows::Win32::Foundation::{ERROR_SUCCESS, GetLastError, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Power::SetSuspendState;
use windows::Win32::System::Shutdown::{
    EWX_LOGOFF, EWX_POWEROFF, EWX_REBOOT, ExitWindowsEx, LockWorkStation, SHTDN_REASON_MAJOR_OTHER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{Error, HSTRING, Owned, PCWSTR, w};

/// A taskbar-equivalent shell action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShellAction {
    Network,
    Display,
    Sound,
    Power,
    Lock,
    Sleep,
    Restart,
    Shutdown,
    ToggleBluetooth,
}

fn open_shell_uri(uri: &str) {
    let target = HSTRING::from(uri);
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            &target,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn with_shutdown_privilege(
    action: impl FnOnce() -> windows::core::Result<()>,
) -> windows::core::Result<()> {
    unsafe {
        let mut luid = LUID::default();
        LookupPrivilegeValueW(PCWSTR::null(), SE_SHUTDOWN_NAME, &mut luid)?;
        let mut handle = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut handle,
        )?;
        let token = Owned::new(handle);
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let mut previous = TOKEN_PRIVILEGES::default();
        AdjustTokenPrivileges(
            *token,
            false,
            Some(&privileges),
            size_of::<TOKEN_PRIVILEGES>() as u32,
            Some(&mut previous),
            Some(&mut 0),
        )?;
        let assigned = GetLastError();
        if assigned != ERROR_SUCCESS {
            return Err(assigned.into());
        }
        let result = action();
        let restored = AdjustTokenPrivileges(*token, false, Some(&previous), 0, None, None);
        result.and(restored)
    }
}

fn suspend() -> windows::core::Result<()> {
    with_shutdown_privilege(|| {
        if unsafe { SetSuspendState(false, false, false) } {
            Ok(())
        } else {
            Err(Error::from_thread())
        }
    })
}

/// Signs out the current Windows user session via `ExitWindowsEx`.
pub fn sign_out() {
    if let Err(error) = unsafe { ExitWindowsEx(EWX_LOGOFF, SHTDN_REASON_MAJOR_OTHER) } {
        eprintln!("Could not sign out of Windows: {error}");
    }
}

/// Opens the shell-owned surface for one bar action.
pub fn activate(action: ShellAction) {
    match action {
        ShellAction::Network => open_shell_uri("ms-settings:network-status"),
        ShellAction::Display => open_shell_uri("ms-settings:display"),
        ShellAction::Sound => open_shell_uri("ms-settings:sound"),
        ShellAction::Power => open_shell_uri("ms-settings:powersleep"),
        ShellAction::Lock => {
            if let Err(error) = unsafe { LockWorkStation() } {
                eprintln!("Could not lock Windows: {error}");
            }
        }
        ShellAction::Sleep => {
            if let Err(error) = suspend() {
                eprintln!("Could not put Windows to sleep: {error}");
            }
        }
        ShellAction::Restart => {
            if let Err(error) = with_shutdown_privilege(|| unsafe {
                ExitWindowsEx(EWX_REBOOT, SHTDN_REASON_MAJOR_OTHER)
            }) {
                eprintln!("Could not restart Windows: {error}");
            }
        }
        ShellAction::Shutdown => {
            if let Err(error) = with_shutdown_privilege(|| unsafe {
                ExitWindowsEx(EWX_POWEROFF, SHTDN_REASON_MAJOR_OTHER)
            }) {
                eprintln!("Could not shut down Windows: {error}");
            }
        }
        ShellAction::ToggleBluetooth => {
            std::thread::spawn(|| {
                let _ = crate::connectivity::toggle_radio(
                    windows::Devices::Radios::RadioKind::Bluetooth,
                );
            });
        }
    }
}

/// Opens a safe protocol URL (e.g. `https://...`, `ms-settings:...`) via the
/// Windows shell.
pub fn open_url(url: &str) {
    let target = HSTRING::from(url);
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(target.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}
