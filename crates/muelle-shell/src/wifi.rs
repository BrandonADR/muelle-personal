//! Native Windows Wi-Fi network listing, profile creation, connecting, and
//! disconnecting via `wlanapi.dll` (`Win32::NetworkManagement::WiFi`).

use std::collections::HashMap;
use std::ffi::c_void;
use std::time::Duration;

use windows::{
    Win32::{
        Foundation::{ERROR_ACCESS_DENIED, ERROR_SUCCESS, HANDLE},
        NetworkManagement::WiFi::{
            DOT11_AUTH_ALGO_80211_OPEN, DOT11_AUTH_ALGO_RSNA_PSK, DOT11_AUTH_ALGO_WPA_PSK,
            DOT11_AUTH_ALGO_WPA3_SAE, DOT11_CIPHER_ALGO_NONE, DOT11_CIPHER_ALGO_TKIP,
            WLAN_AVAILABLE_NETWORK, WLAN_AVAILABLE_NETWORK_CONNECTED,
            WLAN_AVAILABLE_NETWORK_HAS_PROFILE,
            WLAN_AVAILABLE_NETWORK_INCLUDE_ALL_MANUAL_HIDDEN_PROFILES, WLAN_AVAILABLE_NETWORK_LIST,
            WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO, WLAN_INTERFACE_INFO_LIST,
            WLAN_PROFILE_USER, WlanCloseHandle, WlanConnect, WlanDisconnect, WlanEnumInterfaces,
            WlanFreeMemory, WlanGetAvailableNetworkList, WlanOpenHandle, WlanScan, WlanSetProfile,
            dot11_BSS_type_any, wlan_connection_mode_profile,
        },
    },
    core::{GUID, HSTRING, PCWSTR},
};

/// Simplified Wi-Fi authentication family supported for inline profile creation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiAuth {
    Open,
    WpaPersonal,
    Wpa2Personal,
    Wpa3Sae,
    Enterprise,
}

/// Simplified Wi-Fi cipher suite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiCipher {
    None,
    Tkip,
    Aes,
}

/// An available Wi-Fi network visible to the primary wireless adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiNetwork {
    pub ssid: String,
    /// Non-empty when Windows already has a saved profile for this SSID.
    pub profile_name: String,
    /// Signal quality 0–100.
    pub signal: u8,
    pub secured: bool,
    pub connected: bool,
    pub auth: WifiAuth,
    pub cipher: WifiCipher,
}

/// Outcome of attempting to connect to a `WifiNetwork`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectResult {
    /// Connected (or connection handshaking) successfully.
    Connected,
    /// Network requires credentials (password) to create a profile.
    NeedsPassword,
    /// Enterprise / unsupported auth that requires Windows Settings.
    NeedsEnterpriseSettings,
    /// Adapter unavailable, rejected credentials, or timeout.
    Failed,
}

struct WlanHandle(HANDLE);

impl WlanHandle {
    fn open() -> Option<Self> {
        let mut version = 0u32;
        let mut handle = HANDLE::default();
        // SAFETY: Standard WlanOpenHandle call with client version 2.
        let status = unsafe { WlanOpenHandle(2, None, &mut version, &mut handle) };
        if status == ERROR_SUCCESS.0 && !handle.is_invalid() {
            Some(Self(handle))
        } else {
            None
        }
    }

    fn first_interface(&self) -> Option<GUID> {
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        // SAFETY: Valid WLAN handle; `list` is freed with `WlanFreeMemory`.
        let status = unsafe { WlanEnumInterfaces(self.0, None, &mut list) };
        if status != ERROR_SUCCESS.0 || list.is_null() {
            return None;
        }
        // SAFETY: `list` is non-null and initialized by `WlanEnumInterfaces`.
        let guid = unsafe {
            let count = (*list).dwNumberOfItems as usize;
            if count == 0 {
                None
            } else {
                let first: *const WLAN_INTERFACE_INFO = (*list).InterfaceInfo.as_ptr();
                Some((*first).InterfaceGuid)
            }
        };
        // SAFETY: Frees buffer allocated by `WlanEnumInterfaces`.
        unsafe {
            WlanFreeMemory(list.cast::<c_void>());
        }
        guid
    }
}

impl Drop for WlanHandle {
    fn drop(&mut self) {
        // SAFETY: Closes the handle opened by `WlanOpenHandle`.
        unsafe {
            let _ = WlanCloseHandle(self.0, None);
        }
    }
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn ssid_hex(ssid: &str) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(ssid.len() * 2);
    for b in ssid.as_bytes() {
        let _ = write!(hex, "{b:02X}");
    }
    hex
}

fn build_profile_xml(
    ssid: &str,
    auth: WifiAuth,
    cipher: WifiCipher,
    password: Option<&str>,
) -> String {
    let escaped_ssid = xml_escape(ssid);
    let hex = ssid_hex(ssid);
    let (auth_str, enc_str, needs_key) = match auth {
        WifiAuth::Open => ("open", "none", false),
        WifiAuth::WpaPersonal => (
            "WPAPSK",
            match cipher {
                WifiCipher::Tkip => "TKIP",
                _ => "AES",
            },
            true,
        ),
        WifiAuth::Wpa2Personal => ("WPA2PSK", "AES", true),
        WifiAuth::Wpa3Sae => ("WPA3SAE", "AES", true),
        WifiAuth::Enterprise => ("WPA2PSK", "AES", true),
    };
    let shared_key = if needs_key {
        let escaped_pw = xml_escape(password.unwrap_or(""));
        format!(
            "<sharedKey><keyType>passPhrase</keyType><protected>false</protected><keyMaterial>{escaped_pw}</keyMaterial></sharedKey>"
        )
    } else {
        String::new()
    };
    format!(
        r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
  <name>{escaped_ssid}</name>
  <SSIDConfig>
    <SSID>
      <hex>{hex}</hex>
      <name>{escaped_ssid}</name>
    </SSID>
  </SSIDConfig>
  <connectionType>ESS</connectionType>
  <connectionMode>auto</connectionMode>
  <MSM>
    <security>
      <authEncryption>
        <authentication>{auth_str}</authentication>
        <encryption>{enc_str}</encryption>
        <useOneX>false</useOneX>
      </authEncryption>
      {shared_key}
    </security>
  </MSM>
</WLANProfile>"#
    )
}

fn map_auth(
    algo: windows::Win32::NetworkManagement::WiFi::DOT11_AUTH_ALGORITHM,
    secured: bool,
) -> WifiAuth {
    if !secured || algo == DOT11_AUTH_ALGO_80211_OPEN {
        WifiAuth::Open
    } else if algo == DOT11_AUTH_ALGO_WPA3_SAE {
        WifiAuth::Wpa3Sae
    } else if algo == DOT11_AUTH_ALGO_RSNA_PSK {
        WifiAuth::Wpa2Personal
    } else if algo == DOT11_AUTH_ALGO_WPA_PSK {
        WifiAuth::WpaPersonal
    } else {
        WifiAuth::Enterprise
    }
}

fn map_cipher(algo: windows::Win32::NetworkManagement::WiFi::DOT11_CIPHER_ALGORITHM) -> WifiCipher {
    if algo == DOT11_CIPHER_ALGO_NONE {
        WifiCipher::None
    } else if algo == DOT11_CIPHER_ALGO_TKIP {
        WifiCipher::Tkip
    } else {
        WifiCipher::Aes
    }
}

/// Triggers an asynchronous Wi-Fi scan on the primary wireless adapter.
pub fn trigger_scan() {
    let Some(wlan) = WlanHandle::open() else {
        return;
    };
    let Some(guid) = wlan.first_interface() else {
        return;
    };
    // SAFETY: Valid WLAN handle and interface GUID.
    unsafe {
        let _ = WlanScan(wlan.0, &guid, None, None, None);
    }
}

/// Lists available Wi-Fi networks, deduplicated by SSID and sorted with the
/// connected network first, then saved profiles, then strongest signal.
#[must_use]
pub fn list_networks() -> Vec<WifiNetwork> {
    let Some(wlan) = WlanHandle::open() else {
        return Vec::new();
    };
    let Some(guid) = wlan.first_interface() else {
        return Vec::new();
    };

    let mut list: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
    // SAFETY: Valid WLAN handle and interface GUID; freed via `WlanFreeMemory`.
    let status = unsafe {
        WlanGetAvailableNetworkList(
            wlan.0,
            &guid,
            WLAN_AVAILABLE_NETWORK_INCLUDE_ALL_MANUAL_HIDDEN_PROFILES,
            None,
            &mut list,
        )
    };
    if status != ERROR_SUCCESS.0 || list.is_null() {
        return Vec::new();
    }

    let mut by_ssid: HashMap<String, WifiNetwork> = HashMap::new();
    // SAFETY: `list` is valid and `Network` has `dwNumberOfItems` contiguous items.
    unsafe {
        let count = (*list).dwNumberOfItems as usize;
        let ptr: *const WLAN_AVAILABLE_NETWORK = (*list).Network.as_ptr();
        for i in 0..count {
            let item = &*ptr.add(i);
            let len = (item.dot11Ssid.uSSIDLength as usize).min(item.dot11Ssid.ucSSID.len());
            if len == 0 {
                continue;
            }
            let ssid = String::from_utf8_lossy(&item.dot11Ssid.ucSSID[..len])
                .trim()
                .to_owned();
            if ssid.is_empty() {
                continue;
            }
            let connected = (item.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED) != 0;
            let has_profile = (item.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE) != 0;
            let profile_name = if has_profile {
                wide_to_string(&item.strProfileName)
            } else {
                String::new()
            };
            let signal = item.wlanSignalQuality.min(100) as u8;
            let secured = item.bSecurityEnabled.as_bool();
            let auth = map_auth(item.dot11DefaultAuthAlgorithm, secured);
            let cipher = map_cipher(item.dot11DefaultCipherAlgorithm);

            by_ssid
                .entry(ssid.clone())
                .and_modify(|existing| {
                    if connected {
                        existing.connected = true;
                    }
                    if existing.profile_name.is_empty() && !profile_name.is_empty() {
                        existing.profile_name = profile_name.clone();
                    }
                    if signal > existing.signal {
                        existing.signal = signal;
                        existing.auth = auth;
                        existing.cipher = cipher;
                    }
                    existing.secured |= secured;
                })
                .or_insert(WifiNetwork {
                    ssid,
                    profile_name,
                    signal,
                    secured,
                    connected,
                    auth,
                    cipher,
                });
        }
        WlanFreeMemory(list.cast::<c_void>());
    }

    let mut out: Vec<WifiNetwork> = by_ssid.into_values().collect();
    out.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| (!b.profile_name.is_empty()).cmp(&(!a.profile_name.is_empty())))
            .then_with(|| b.signal.cmp(&a.signal))
            .then_with(|| a.ssid.to_lowercase().cmp(&b.ssid.to_lowercase()))
    });
    out
}

/// Returns the SSID of the currently connected Wi-Fi network, if any.
#[must_use]
pub fn connected_ssid() -> Option<String> {
    list_networks()
        .into_iter()
        .find(|n| n.connected)
        .map(|n| n.ssid)
}

fn connect_profile(wlan: &WlanHandle, guid: &GUID, profile_name: &str) -> bool {
    let profile = HSTRING::from(profile_name);
    let params = WLAN_CONNECTION_PARAMETERS {
        wlanConnectionMode: wlan_connection_mode_profile,
        strProfile: PCWSTR(profile.as_ptr()),
        pDot11Ssid: std::ptr::null_mut(),
        pDesiredBssidList: std::ptr::null_mut(),
        dot11BssType: dot11_BSS_type_any,
        dwFlags: 0,
    };
    // SAFETY: `profile` outlives the `WlanConnect` call.
    unsafe { WlanConnect(wlan.0, guid, &params, None) == ERROR_SUCCESS.0 }
}

fn set_profile_xml(wlan: &WlanHandle, guid: &GUID, xml: &str) -> bool {
    let wide = HSTRING::from(xml);
    let mut reason = 0u32;
    // SAFETY: Valid WLAN handle, GUID, and NUL-terminated XML string.
    let status = unsafe {
        WlanSetProfile(
            wlan.0,
            guid,
            0,
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            true,
            None,
            &mut reason,
        )
    };
    if status == ERROR_SUCCESS.0 {
        return true;
    }
    if status == ERROR_ACCESS_DENIED.0 {
        // Fallback to per-user profile if all-user profile creation is denied.
        let status_user = unsafe {
            WlanSetProfile(
                wlan.0,
                guid,
                WLAN_PROFILE_USER,
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
                true,
                None,
                &mut reason,
            )
        };
        return status_user == ERROR_SUCCESS.0;
    }
    false
}

fn wait_until_connected(ssid: &str) -> bool {
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(500));
        if connected_ssid().as_deref() == Some(ssid) {
            return true;
        }
    }
    false
}

/// Connects to a saved or open Wi-Fi network directly.
/// Returns `NeedsPassword` for unsaved personal networks or
/// `NeedsEnterpriseSettings` for 802.1X enterprise networks.
pub fn connect(network: &WifiNetwork) -> ConnectResult {
    let Some(wlan) = WlanHandle::open() else {
        return ConnectResult::Failed;
    };
    let Some(guid) = wlan.first_interface() else {
        return ConnectResult::Failed;
    };

    if !network.profile_name.is_empty() {
        if connect_profile(&wlan, &guid, &network.profile_name) {
            let _ = wait_until_connected(&network.ssid);
            return ConnectResult::Connected;
        }
        return ConnectResult::Failed;
    }

    if !network.secured || network.auth == WifiAuth::Open {
        let xml = build_profile_xml(&network.ssid, WifiAuth::Open, WifiCipher::None, None);
        if set_profile_xml(&wlan, &guid, &xml)
            && connect_profile(&wlan, &guid, &network.ssid)
            && wait_until_connected(&network.ssid)
        {
            return ConnectResult::Connected;
        }
        return ConnectResult::Failed;
    }

    if network.auth == WifiAuth::Enterprise {
        return ConnectResult::NeedsEnterpriseSettings;
    }

    ConnectResult::NeedsPassword
}

/// Creates/updates a Windows WLAN profile with `password` and connects directly.
pub fn connect_with_password(network: &WifiNetwork, password: &str) -> ConnectResult {
    if network.auth == WifiAuth::Enterprise {
        return ConnectResult::NeedsEnterpriseSettings;
    }
    let Some(wlan) = WlanHandle::open() else {
        return ConnectResult::Failed;
    };
    let Some(guid) = wlan.first_interface() else {
        return ConnectResult::Failed;
    };

    let mut saved = set_profile_xml(
        &wlan,
        &guid,
        &build_profile_xml(&network.ssid, network.auth, network.cipher, Some(password)),
    );
    // Some adapters advertise WPA3-SAE transition mode; fall back to WPA2PSK if rejected.
    if !saved && network.auth == WifiAuth::Wpa3Sae {
        saved = set_profile_xml(
            &wlan,
            &guid,
            &build_profile_xml(
                &network.ssid,
                WifiAuth::Wpa2Personal,
                WifiCipher::Aes,
                Some(password),
            ),
        );
    }
    if !saved {
        return ConnectResult::Failed;
    }
    if !connect_profile(&wlan, &guid, &network.ssid) {
        return ConnectResult::Failed;
    }
    if wait_until_connected(&network.ssid) {
        ConnectResult::Connected
    } else {
        ConnectResult::Failed
    }
}

/// Disconnects the primary Wi-Fi interface from its current network.
pub fn disconnect() -> bool {
    let Some(wlan) = WlanHandle::open() else {
        return false;
    };
    let Some(guid) = wlan.first_interface() else {
        return false;
    };
    // SAFETY: Valid WLAN handle and interface GUID.
    unsafe { WlanDisconnect(wlan.0, &guid, None) == ERROR_SUCCESS.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_xml_special_characters() {
        assert_eq!(xml_escape("A&B<C>\"'"), "A&amp;B&lt;C&gt;&quot;&apos;");
    }

    #[test]
    fn builds_wpa2_and_open_profile_xml() {
        let wpa2 = build_profile_xml(
            "Café & Co",
            WifiAuth::Wpa2Personal,
            WifiCipher::Aes,
            Some("p@ss<1>"),
        );
        assert!(wpa2.contains("<name>Caf\u{00E9} &amp; Co</name>"));
        assert!(wpa2.contains("<authentication>WPA2PSK</authentication>"));
        assert!(wpa2.contains("<encryption>AES</encryption>"));
        assert!(wpa2.contains("<keyMaterial>p@ss&lt;1&gt;</keyMaterial>"));

        let open = build_profile_xml("FreeWifi", WifiAuth::Open, WifiCipher::None, None);
        assert!(open.contains("<authentication>open</authentication>"));
        assert!(open.contains("<encryption>none</encryption>"));
        assert!(!open.contains("<sharedKey>"));
    }
}
