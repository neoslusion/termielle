//! Windows actions the shell hands off: power, lock and Settings pages.

use std::process::Command;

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
    let _ = Command::new("explorer.exe").arg(uri).spawn();
}

fn suspend() -> windows::core::Result<()> {
    use windows::Win32::Foundation::{ERROR_SUCCESS, GetLastError, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::{
        Power::SetSuspendState,
        Threading::{GetCurrentProcess, OpenProcessToken},
    };
    use windows::core::{Error, Owned, PCWSTR};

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
        let result = if SetSuspendState(false, false, false) {
            Ok(())
        } else {
            Err(Error::from_thread())
        };
        let restored = AdjustTokenPrivileges(*token, false, Some(&previous), 0, None, None);
        result.and(restored)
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
            if let Err(error) = unsafe { windows::Win32::System::Shutdown::LockWorkStation() } {
                eprintln!("Could not lock Windows: {error}");
            }
        }
        ShellAction::Sleep => {
            if let Err(error) = suspend() {
                eprintln!("Could not put Windows to sleep: {error}");
            }
        }
        ShellAction::Restart => {
            let _ = Command::new("shutdown.exe")
                .arg("/r")
                .arg("/t")
                .arg("0")
                .spawn();
        }
        ShellAction::Shutdown => {
            let _ = Command::new("shutdown.exe")
                .arg("/s")
                .arg("/t")
                .arg("0")
                .spawn();
        }
        ShellAction::ToggleBluetooth => {
            std::thread::spawn(|| {
                let _ = crate::bar::connectivity::toggle_radio(
                    windows::Devices::Radios::RadioKind::Bluetooth,
                );
            });
        }
    }
}
