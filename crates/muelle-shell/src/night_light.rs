//! Windows 10/11 Night Light (blue light reduction) reader and toggler.
//!
//! Reads and updates Windows' CloudStore `bluelightreductionstate` binary blob
//! under `HKCU`. If the key is absent or uses an unrecognized layout, `toggle`
//! returns `false` so callers can fall back to `ms-settings:nightlight`.

use windows::{
    Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_BINARY, RRF_RT_REG_BINARY,
        RegCloseKey, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    },
    core::{PCWSTR, w},
};

const STATE_KEY: PCWSTR = w!(
    r"Software\Microsoft\Windows\CurrentVersion\CloudStore\Store\DefaultAccount\Current\default$windows.data.bluelightreduction.bluelightreductionstate\windows.data.bluelightreduction.bluelightreductionstate"
);

fn read_blob() -> Option<Vec<u8>> {
    let mut size = 0u32;
    // SAFETY: Queries the size of the REG_BINARY value first.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            STATE_KEY,
            w!("Data"),
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut size),
        )
    };
    if status.is_err() || !(24..=256).contains(&size) {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    // SAFETY: Reads `size` bytes into our allocated buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            STATE_KEY,
            w!("Data"),
            RRF_RT_REG_BINARY,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    status.is_ok().then_some(buf)
}

fn write_blob(data: &[u8]) -> bool {
    let mut key = HKEY::default();
    // SAFETY: Opens the HKCU CloudStore key for writing and closes it before returning.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            STATE_KEY,
            Some(0),
            KEY_READ | KEY_SET_VALUE,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        let ok = RegSetValueExW(key, w!("Data"), Some(0), REG_BINARY, Some(data)).is_ok();
        let _ = RegCloseKey(key);
        ok
    }
}

/// Checks whether a CloudStore `bluelightreductionstate` blob represents ON.
fn blob_is_enabled(data: &[u8]) -> bool {
    data.len() >= 25 && data[18] == 0x15 && data[23] == 0x10 && data[24] == 0x00
}

fn bump_timestamp(data: &mut [u8]) {
    for b in data.iter_mut().take(15).skip(10) {
        if *b != 0xFF {
            *b = b.wrapping_add(1);
            break;
        }
        *b = 0;
    }
}

/// Transforms a CloudStore `bluelightreductionstate` blob to the opposite state.
fn toggle_blob(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 41 {
        return None;
    }
    let mut next = if blob_is_enabled(data) {
        // ON (43 bytes) -> OFF (41 bytes): drop bytes 23..25 and set byte 18 to 0x13.
        if data.len() < 43 {
            return None;
        }
        let mut out = vec![0u8; data.len() - 2];
        out[..23].copy_from_slice(&data[..23]);
        out[18] = 0x13;
        out[23..].copy_from_slice(&data[25..]);
        out
    } else {
        // OFF (41 bytes) -> ON (43 bytes): insert [0x10, 0x00] at 23..25 and set byte 18 to 0x15.
        let mut out = vec![0u8; data.len() + 2];
        out[..23].copy_from_slice(&data[..23]);
        out[18] = 0x15;
        out[23] = 0x10;
        out[24] = 0x00;
        out[25..].copy_from_slice(&data[23..]);
        out
    };
    bump_timestamp(&mut next);
    Some(next)
}

/// Returns whether Windows Night Light is currently enabled.
#[must_use]
pub fn is_enabled() -> bool {
    read_blob().is_some_and(|b| blob_is_enabled(&b))
}

/// Toggles Windows Night Light and returns `Some(new_state)` on success.
#[must_use]
pub fn toggle() -> Option<bool> {
    let current = read_blob()?;
    let next = toggle_blob(&current)?;
    let now_on = blob_is_enabled(&next);
    write_blob(&next).then_some(now_on)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_blob_round_trips_between_off_and_on() {
        let mut off = vec![0u8; 41];
        off[18] = 0x13;
        off[10] = 0x05;
        assert!(!blob_is_enabled(&off));

        let Some(on) = toggle_blob(&off) else {
            panic!("off -> on");
        };
        assert_eq!(on.len(), 43);
        assert!(blob_is_enabled(&on));
        assert_eq!(on[10], 0x06);

        let Some(off_again) = toggle_blob(&on) else {
            panic!("on -> off");
        };
        assert_eq!(off_again.len(), 41);
        assert!(!blob_is_enabled(&off_again));
        assert_eq!(off_again[10], 0x07);
    }
}
