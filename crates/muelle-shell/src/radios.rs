//! WinRT radio state reading and toggling for Wi-Fi and Bluetooth, plus a
//! helper to open `ms-settings:` pages from the Control Center.

use windows::{
    Devices::Radios::{Radio, RadioKind, RadioState},
    Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    core::{HSTRING, PCWSTR, w},
};

/// Current on/off state of the system's Wi-Fi and Bluetooth radios.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RadioStates {
    pub wifi: Option<bool>,
    pub bluetooth: Option<bool>,
}

/// Reads current Wi-Fi and Bluetooth radio states via WinRT.
/// Intended to be called from a background thread (blocking `.get()`).
#[must_use]
pub fn read_states() -> RadioStates {
    let mut states = RadioStates::default();
    let Ok(op) = Radio::GetRadiosAsync() else {
        return states;
    };
    let Ok(radios) = op.join() else {
        return states;
    };
    for radio in radios {
        let Ok(kind) = radio.Kind() else {
            continue;
        };
        let is_on = radio.State().is_ok_and(|s| s == RadioState::On);
        match kind {
            RadioKind::WiFi => {
                states.wifi = Some(states.wifi.unwrap_or(false) || is_on);
            }
            RadioKind::Bluetooth => {
                states.bluetooth = Some(states.bluetooth.unwrap_or(false) || is_on);
            }
            _ => {}
        }
    }
    states
}

fn set_kind(target: RadioKind, on: bool) -> bool {
    let Ok(op) = Radio::GetRadiosAsync() else {
        return false;
    };
    let Ok(radios) = op.join() else {
        return false;
    };
    let desired = if on { RadioState::On } else { RadioState::Off };
    let mut changed = false;
    for radio in radios {
        if radio.Kind().ok() == Some(target)
            && let Ok(set_op) = radio.SetStateAsync(desired)
            && set_op.join().is_ok()
        {
            changed = true;
        }
    }
    changed
}

/// Turns Wi-Fi radios on or off. Call from a background thread.
pub fn set_wifi(on: bool) -> bool {
    set_kind(RadioKind::WiFi, on)
}

/// Turns Bluetooth radios on or off. Call from a background thread.
pub fn set_bluetooth(on: bool) -> bool {
    set_kind(RadioKind::Bluetooth, on)
}

/// Opens a Windows Settings URI such as `ms-settings:network-wifi`.
pub fn open_settings_uri(uri: &str) {
    let wide = HSTRING::from(uri);
    // SAFETY: Standard ShellExecuteW on an `ms-settings:` URI.
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}
