//! Classic Bluetooth (BR/EDR) helpers.
//!
//! AirPods pair with Windows over Classic Bluetooth (A2DP), not over BLE GATT,
//! and once connected they stop advertising a named BLE beacon. BLE scanning
//! alone therefore never finds a connected AirPods; the Win32 Bluetooth API
//! gives us the paired/connected Classic devices (name + BR/EDR address).
//!
//! The BR/EDR address is also what the AAP L2CAP probe needs, and the
//! `VID`/`PID` values Windows stores for the pairing identify the Apple model
//! (e.g. PID `0x2027` = AirPods Pro 3), matching the model id in Apple's BLE
//! proximity advertisement.

use crate::audio::winreg as reg;

/// True for Apple audio products (AirPods, Beats, Powerbeats).
pub fn is_apple_name(name: &str) -> bool {
    let n: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    n.contains("airpods") || n.contains("beats") || n.contains("powerbeats")
}

/// Strips separators from a Bluetooth address and returns 12 upper-case hex digits.
pub fn normalize_bt_address(s: &str) -> Option<String> {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() == 12 { Some(hex.to_ascii_uppercase()) } else { None }
}

/// `"F8D3F0B19729"` -> `"F8:D3:F0:B1:97:29"`.
pub fn bt_addr_colons(hex12: &str) -> String {
    let h = normalize_bt_address(hex12).unwrap_or_else(|| hex12.to_ascii_uppercase());
    (0..6)
        .map(|i| &h[i * 2..i * 2 + 2])
        .collect::<Vec<_>>()
        .join(":")
}

/// Apple product id (matches Apple's BLE proximity model id) of a paired Classic
/// device, read from `BTHPORT\Parameters\Devices\<addr>` when accessible.
pub fn apple_pid_for_address(address: &str) -> Option<u16> {
    let hex = normalize_bt_address(address)?.to_ascii_lowercase();
    let path = format!(r"SYSTEM\CurrentControlSet\Services\BTHPORT\Parameters\Devices\{hex}");
    let key = reg::open(&path)?;
    let vid = reg::dword_value(&key, "VID")?;
    if vid != 0x004C {
        return None;
    }
    let pid = reg::dword_value(&key, "PID")?;
    u16::try_from(pid).ok()
}

/// A paired/connected Classic Bluetooth audio device.
#[derive(Debug, Clone)]
pub struct ClassicAudioDevice {
    pub name: String,
    pub address: String,
    pub connected: bool,
    pub apple_pid: Option<u16>,
}

#[cfg(windows)]
pub fn enumerate_audio_devices(connected_only: bool) -> Vec<ClassicAudioDevice> {
    use windows_sys::Win32::Devices::Bluetooth::{
        BLUETOOTH_DEVICE_INFO, BLUETOOTH_DEVICE_SEARCH_PARAMS, BLUETOOTH_FIND_RADIO_PARAMS,
        BluetoothFindDeviceClose, BluetoothFindFirstDevice, BluetoothFindFirstRadio,
        BluetoothFindNextDevice, BluetoothFindNextRadio, BluetoothFindRadioClose,
    };
    use windows_sys::Win32::Foundation::CloseHandle;

    let mut out = Vec::new();
    let mut frp: BLUETOOTH_FIND_RADIO_PARAMS =
        unsafe { std::mem::zeroed::<BLUETOOTH_FIND_RADIO_PARAMS>() };
    frp.dwSize = std::mem::size_of::<BLUETOOTH_FIND_RADIO_PARAMS>() as u32;
    let mut radio = std::ptr::null_mut();
    let hfind_radio = unsafe { BluetoothFindFirstRadio(&frp, &mut radio) };
    if hfind_radio.is_null() {
        return out;
    }
    loop {
        let mut sp: BLUETOOTH_DEVICE_SEARCH_PARAMS = unsafe { std::mem::zeroed() };
        sp.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32;
        sp.fReturnAuthenticated = 1;
        sp.fReturnRemembered = 1;
        sp.fReturnUnknown = 0;
        sp.fReturnConnected = 1;
        sp.fIssueInquiry = 0;
        sp.hRadio = radio;

        let mut info: BLUETOOTH_DEVICE_INFO = unsafe { std::mem::zeroed() };
        info.dwSize = std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32;
        let hdev = unsafe { BluetoothFindFirstDevice(&sp, &mut info) };
        if !hdev.is_null() {
            loop {
                let len = info.szName.iter().position(|&c| c == 0).unwrap_or(info.szName.len());
                let name = String::from_utf16_lossy(&info.szName[..len]);
                let connected = info.fConnected != 0;
                // Major device class 4 = Audio/Video (headphones, headsets, speakers).
                let is_audio = (info.ulClassofDevice & 0x1F00) == 0x0400;
                if !name.is_empty() && is_audio && (!connected_only || connected) {
                    let raw = unsafe { info.Address.Anonymous.ullLong };
                    let address = bt_addr_colons(&format!("{raw:012X}"));
                    let apple_pid = apple_pid_for_address(&address);
                    out.push(ClassicAudioDevice { name, address, connected, apple_pid });
                }
                if unsafe { BluetoothFindNextDevice(hdev, &mut info) } == 0 {
                    break;
                }
            }
            unsafe {
                BluetoothFindDeviceClose(hdev);
            }
        }
        unsafe {
            CloseHandle(radio);
        }
        let mut next_radio = std::ptr::null_mut();
        if unsafe { BluetoothFindNextRadio(hfind_radio, &mut next_radio) } == 0 {
            break;
        }
        radio = next_radio;
    }
    unsafe {
        BluetoothFindRadioClose(hfind_radio);
    }
    out
}

#[cfg(not(windows))]
pub fn enumerate_audio_devices(_connected_only: bool) -> Vec<ClassicAudioDevice> {
    Vec::new()
}

/// Apple audio devices (AirPods/Beats) currently connected over Classic Bluetooth.
pub fn connected_apple_devices() -> Vec<ClassicAudioDevice> {
    enumerate_audio_devices(true)
        .into_iter()
        .filter(|d| is_apple_name(&d.name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_name_matching() {
        assert!(is_apple_name("Ben's AirPods Pro #2 - Find My"));
        assert!(is_apple_name("AirPods Pro"));
        assert!(is_apple_name("Beats Fit Pro"));
        assert!(!is_apple_name("Px7 S2"));
        assert!(!is_apple_name("ROAR 1"));
    }

    #[test]
    fn bt_address_formatting() {
        assert_eq!(normalize_bt_address("F8:D3:F0:B1:97:29").as_deref(), Some("F8D3F0B19729"));
        assert_eq!(normalize_bt_address("f8-d3-f0-b1-97-29").as_deref(), Some("F8D3F0B19729"));
        assert_eq!(normalize_bt_address("nope"), None);
        assert_eq!(bt_addr_colons("f8d3f0b19729"), "F8:D3:F0:B1:97:29");
    }
}
