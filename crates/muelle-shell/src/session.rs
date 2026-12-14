//! Locking, sleeping, hibernating, restarting, shutting down, installing
//! pending Windows updates on power actions, and signing out, as the Start
//! menu does. Apps are asked to close, never forced, so each can still offer
//! to save.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::{
    Win32::{
        Foundation::{ERROR_NOT_ALL_ASSIGNED, ERROR_SUCCESS, GetLastError, HANDLE, WIN32_ERROR},
        Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
            TOKEN_QUERY,
        },
        System::{
            Power::SetSuspendState,
            Registry::{
                HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_VALUE_TYPE, RegCloseKey,
                RegOpenKeyExW, RegQueryValueExW,
            },
            Shutdown::{
                EWX_HYBRID_SHUTDOWN, EWX_LOGOFF, EWX_POWEROFF, EWX_REBOOT, EWX_SHUTDOWN,
                EXIT_WINDOWS_FLAGS, ExitWindowsEx, InitiateShutdownW, LockWorkStation,
                SHTDN_REASON_FLAG_PLANNED, SHTDN_REASON_MAJOR_OPERATINGSYSTEM,
                SHTDN_REASON_MAJOR_OTHER, SHTDN_REASON_MINOR_UPGRADE, SHUTDOWN_FLAGS,
                SHUTDOWN_HYBRID, SHUTDOWN_INSTALL_UPDATES, SHUTDOWN_POWEROFF, SHUTDOWN_REASON,
                SHUTDOWN_RESTART,
            },
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    },
    core::{Error, HSTRING, Result},
};

/// Bit flags used by Windows' `UpdateOrchestrator\ShutdownFlyoutOptions` DWORD.
const FLYOUT_RESTART: u32 = 0x1;
const FLYOUT_UPDATE_AND_RESTART: u32 = 0x2;
const FLYOUT_SHUT_DOWN: u32 = 0x4;
const FLYOUT_UPDATE_AND_SHUT_DOWN: u32 = 0x8;

/// Which power actions the native Windows Start Menu would currently offer,
/// reflecting pending Windows Updates (optional or mandatory) and Hibernate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PowerOptions {
    pub show_hibernate: bool,
    pub show_restart: bool,
    pub show_update_and_restart: bool,
    pub show_shut_down: bool,
    pub show_update_and_shut_down: bool,
}

impl Default for PowerOptions {
    fn default() -> Self {
        Self {
            show_hibernate: false,
            show_restart: true,
            show_update_and_restart: false,
            show_shut_down: true,
            show_update_and_shut_down: false,
        }
    }
}

impl PowerOptions {
    /// Whether Windows has updates waiting to install on restart or shutdown.
    #[must_use]
    pub fn has_pending_update(self) -> bool {
        self.show_update_and_restart || self.show_update_and_shut_down
    }
}

/// Decodes Windows' native Start Menu power menu choices from the Update
/// Orchestrator flyout bitmask, classic pending-reboot registry keys, and
/// hibernate availability.
#[must_use]
pub fn power_options_from_state(
    flyout_mask: Option<u32>,
    pending_reboot_key: bool,
    show_hibernate: bool,
) -> PowerOptions {
    let bits = flyout_mask.unwrap_or(0) & 0xF;
    if bits != 0 {
        return PowerOptions {
            show_hibernate,
            show_restart: (bits & FLYOUT_RESTART) != 0,
            show_update_and_restart: (bits & FLYOUT_UPDATE_AND_RESTART) != 0,
            show_shut_down: (bits & FLYOUT_SHUT_DOWN) != 0,
            show_update_and_shut_down: (bits & FLYOUT_UPDATE_AND_SHUT_DOWN) != 0,
        };
    }
    if pending_reboot_key {
        return PowerOptions {
            show_hibernate,
            show_restart: true,
            show_update_and_restart: true,
            show_shut_down: true,
            show_update_and_shut_down: true,
        };
    }
    PowerOptions {
        show_hibernate,
        ..PowerOptions::default()
    }
}

/// Queries Windows' current power menu state (read-only registry lookup).
#[must_use]
pub fn power_options() -> PowerOptions {
    let flyout_mask = read_hklm_dword(
        r"SOFTWARE\Microsoft\WindowsUpdate\Orchestrator",
        "ShutdownFlyoutOptions",
    );
    let pending_reboot = hklm_key_exists(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired",
    ) || hklm_key_exists(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending",
    ) || hklm_key_exists(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootInProgress",
    );
    let hibernate_enabled = read_hklm_dword(
        r"SYSTEM\CurrentControlSet\Control\Power",
        "HibernateEnabled",
    )
    .unwrap_or(0)
        != 0;
    let show_hibernate_pref = read_hklm_dword(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\FlyoutMenuSettings",
        "ShowHibernateOption",
    )
    .unwrap_or(0)
        != 0;
    power_options_from_state(
        flyout_mask,
        pending_reboot,
        hibernate_enabled && show_hibernate_pref,
    )
}

fn hklm_key_exists(subkey: &str) -> bool {
    let mut handle = HKEY::default();
    let subkey = HSTRING::from(subkey);
    // SAFETY: Read-only registry key probe; closed immediately if opened.
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, &subkey, Some(0), KEY_READ, &mut handle)
            == ERROR_SUCCESS
        {
            let _ = RegCloseKey(handle);
            true
        } else {
            false
        }
    }
}

fn read_hklm_dword(subkey: &str, value: &str) -> Option<u32> {
    let mut handle = HKEY::default();
    let subkey = HSTRING::from(subkey);
    let value = HSTRING::from(value);
    // SAFETY: Read-only registry lookup into a stack-allocated u32.
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, &subkey, Some(0), KEY_READ, &mut handle)
            != ERROR_SUCCESS
        {
            return None;
        }
        let mut kind = REG_VALUE_TYPE::default();
        let mut data = 0u32;
        let mut size = size_of::<u32>() as u32;
        let status = RegQueryValueExW(
            handle,
            &value,
            None,
            Some(&mut kind),
            Some((&raw mut data).cast()),
            Some(&mut size),
        );
        let _ = RegCloseKey(handle);
        if status == ERROR_SUCCESS && kind == REG_DWORD && size == size_of::<u32>() as u32 {
            Some(data)
        } else {
            None
        }
    }
}

/// Shows the lock screen.
pub fn lock() -> Result<()> {
    // SAFETY: Takes no arguments.
    unsafe { LockWorkStation() }
}

/// Puts the PC to sleep. Returns once it wakes.
pub fn sleep() -> Result<()> {
    allow_shutdown()?;
    // SAFETY: Scalar arguments only: sleep rather than hibernate, letting
    // programs that need to finish do so, with wake timers kept.
    if unsafe { SetSuspendState(false, false, false) } {
        Ok(())
    } else {
        Err(Error::from_thread())
    }
}

/// Hibernates the PC. Returns once it wakes.
pub fn hibernate() -> Result<()> {
    allow_shutdown()?;
    // SAFETY: Scalar arguments only: hibernate cleanly without forcing apps.
    if unsafe { SetSuspendState(true, false, false) } {
        Ok(())
    } else {
        Err(Error::from_thread())
    }
}

pub fn restart() -> Result<()> {
    allow_shutdown()?;
    exit(EWX_REBOOT)
}

/// Installs pending Windows Updates and restarts the PC.
pub fn update_and_restart() -> Result<()> {
    allow_shutdown()?;
    initiate_update_shutdown(SHUTDOWN_RESTART | SHUTDOWN_INSTALL_UPDATES)
}

/// Shuts down, keeping Windows' fast startup where the PC has it.
pub fn shut_down() -> Result<()> {
    allow_shutdown()?;
    let off = EWX_SHUTDOWN | EWX_POWEROFF;
    exit(off | EWX_HYBRID_SHUTDOWN).or_else(|_| exit(off))
}

/// Installs pending Windows Updates and shuts down the PC.
pub fn update_and_shut_down() -> Result<()> {
    allow_shutdown()?;
    let base = SHUTDOWN_POWEROFF | SHUTDOWN_INSTALL_UPDATES;
    initiate_update_shutdown(base | SHUTDOWN_HYBRID).or_else(|_| initiate_update_shutdown(base))
}

pub fn sign_out() -> Result<()> {
    exit(EWX_LOGOFF)
}

fn exit(flags: EXIT_WINDOWS_FLAGS) -> Result<()> {
    let reason = SHUTDOWN_REASON(SHTDN_REASON_MAJOR_OTHER.0 | SHTDN_REASON_FLAG_PLANNED.0);
    // SAFETY: Scalar arguments only.
    unsafe { ExitWindowsEx(flags, reason) }
}

fn initiate_update_shutdown(flags: SHUTDOWN_FLAGS) -> Result<()> {
    let reason = SHUTDOWN_REASON(
        SHTDN_REASON_MAJOR_OPERATINGSYSTEM.0
            | SHTDN_REASON_MINOR_UPGRADE.0
            | SHTDN_REASON_FLAG_PLANNED.0,
    );
    // SAFETY: Local machine (`None`), no dialog message, immediate grace period.
    let code = unsafe { InitiateShutdownW(None, None, 0, flags, reason) };
    if code == ERROR_SUCCESS.0 {
        Ok(())
    } else {
        Err(Error::from_hresult(WIN32_ERROR(code).to_hresult()))
    }
}

/// Turns on this process's right to shut the PC down, which every signed-in
/// user holds but Windows leaves off until asked.
fn allow_shutdown() -> Result<()> {
    let mut raw = HANDLE::default();
    // SAFETY: A pseudo handle for this process and a valid output.
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut raw,
        )?;
    }
    // SAFETY: OpenProcessToken transferred one valid, uniquely owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw.0) };
    let mut privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Attributes: SE_PRIVILEGE_ENABLED,
            ..Default::default()
        }],
    };
    // SAFETY: The structure outlives both calls and the token is live.
    unsafe {
        LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut privileges.Privileges[0].Luid)?;
        AdjustTokenPrivileges(
            HANDLE(token.as_raw_handle()),
            false,
            Some(&raw const privileges),
            0,
            None,
            None,
        )?;
        // Success is also reported when nothing was granted.
        if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
            return Err(Error::from_hresult(ERROR_NOT_ALL_ASSIGNED.to_hresult()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_options_decodes_all_native_windows_update_scenarios() {
        // Normal (no pending updates).
        let normal = power_options_from_state(Some(0), false, false);
        assert!(!normal.has_pending_update());
        assert!(normal.show_restart && normal.show_shut_down);
        assert!(!normal.show_update_and_restart && !normal.show_update_and_shut_down);

        // Optional / deferrable update (mask = 15 = 0b1111): both normal and update options.
        let optional = power_options_from_state(Some(15), false, false);
        assert!(optional.has_pending_update());
        assert!(optional.show_restart && optional.show_update_and_restart);
        assert!(optional.show_shut_down && optional.show_update_and_shut_down);

        // Mandatory / enforced update (mask = 10 = 0b1010): only Update & restart / Update & shut down.
        let mandatory = power_options_from_state(Some(10), false, false);
        assert!(mandatory.has_pending_update());
        assert!(!mandatory.show_restart && mandatory.show_update_and_restart);
        assert!(!mandatory.show_shut_down && mandatory.show_update_and_shut_down);

        // Fallback RebootRequired key when ShutdownFlyoutOptions is 0 or absent.
        let fallback = power_options_from_state(None, true, true);
        assert!(fallback.has_pending_update());
        assert!(fallback.show_hibernate);
        assert!(fallback.show_restart && fallback.show_update_and_restart);
        assert!(fallback.show_shut_down && fallback.show_update_and_shut_down);
    }

    /// Only turns the right on; nothing is shut down.
    #[test]
    #[ignore = "Needs an account allowed to shut the PC down"]
    fn native_the_shutdown_right_can_be_turned_on() -> Result<()> {
        allow_shutdown()
    }
}
