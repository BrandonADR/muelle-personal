//! Paired and connected Bluetooth device enumeration via Win32 Bluetooth APIs.

use windows::{
    Win32::Devices::Bluetooth::{
        BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS, BluetoothFindDeviceClose,
        BluetoothFindFirstDevice, BluetoothFindNextDevice,
    },
    core::BOOL,
};

/// A paired (remembered) or currently connected Bluetooth device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BluetoothDevice {
    pub address: u64,
    pub name: String,
    pub connected: bool,
    pub class_of_device: u32,
}

impl BluetoothDevice {
    /// Returns an appropriate Segoe MDL2 / Fluent icon glyph based on the
    /// Bluetooth major device class (audio, peripheral, phone, etc.).
    #[must_use]
    pub fn icon_glyph(&self) -> char {
        let major = (self.class_of_device >> 8) & 0x1F;
        match major {
            0x04 => '\u{E7F6}', // Audio / Headphones / Speaker
            0x05 => '\u{E962}', // Peripheral (mouse / keyboard / gamepad)
            0x02 => '\u{E8EA}', // Phone
            0x01 => '\u{E7F8}', // Computer
            _ => '\u{E702}',    // Generic Bluetooth
        }
    }
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Lists paired and connected Bluetooth devices without triggering a slow radio inquiry.
/// Sorted with connected devices first, then alphabetically.
#[must_use]
pub fn list_devices() -> Vec<BluetoothDevice> {
    let params = BLUETOOTH_DEVICE_SEARCH_PARAMS {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
        fReturnAuthenticated: BOOL(1),
        fReturnRemembered: BOOL(1),
        fReturnUnknown: BOOL(0),
        fReturnConnected: BOOL(1),
        fIssueInquiry: BOOL(0),
        cTimeoutMultiplier: 0,
        hRadio: windows::Win32::Foundation::HANDLE::default(),
    };
    let mut info = BLUETOOTH_DEVICE_INFO {
        dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
        ..Default::default()
    };

    // SAFETY: Struct sizes are initialized; handle is always closed via `BluetoothFindDeviceClose`.
    let Ok(find) = (unsafe { BluetoothFindFirstDevice(&params, &mut info) }) else {
        return Vec::new();
    };

    let mut devices = Vec::new();
    loop {
        let name = wide_to_string(&info.szName).trim().to_owned();
        if !name.is_empty() {
            // SAFETY: Union access to 64-bit Bluetooth address.
            let address = unsafe { info.Address.Anonymous.ullLong };
            devices.push(BluetoothDevice {
                address,
                name,
                connected: info.fConnected.as_bool(),
                class_of_device: info.ulClassofDevice,
            });
        }
        info = BLUETOOTH_DEVICE_INFO {
            dwSize: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `find` is a valid search handle from `BluetoothFindFirstDevice`.
        if unsafe { BluetoothFindNextDevice(find, &mut info) }.is_err() {
            break;
        }
    }
    // SAFETY: Closes the search handle opened above.
    unsafe {
        let _ = BluetoothFindDeviceClose(find);
    }

    devices.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    devices
}

/// Returns the names of currently connected Bluetooth devices.
#[must_use]
pub fn connected_names() -> Vec<String> {
    list_devices()
        .into_iter()
        .filter(|d| d.connected)
        .map(|d| d.name)
        .collect()
}
