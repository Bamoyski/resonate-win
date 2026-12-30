//! AirPods Pro 3 (Apple Accessory Protocol) transport probe for Windows.
//!
//! AAP runs over a raw L2CAP `SOCK_SEQPACKET` socket on PSM `0x1001`. Windows
//! user-mode Winsock exposes `AF_BTH` only for RFCOMM/`SOCK_STREAM`; the L2CAP
//! PSM 0x1001 channel used by AirPods is not reachable from user mode (this is
//! why projects such as `ntpods` ship a test-signed kernel driver). This module
//! performs the real Winsock probe so `resonate connect` gives an accurate,
//! evidence-based result per machine, and exposes the pure AAP helpers for the
//! driver-backed path and for diagnostics.

use std::net::Ipv6Addr;

use crate::protocols::aap;

pub const AF_BTH: i32 = 32;
pub const BTHPROTO_L2CAP: i32 = 0x0100;
pub const SOCK_STREAM: i32 = 1;

/// Parses `"AA:BB:CC:DD:EE:FF"` into the 48-bit Bluetooth address integer Winsock expects.
pub fn parse_bt_address(addr: &str) -> Option<u64> {
    let hex: String = addr.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 12 {
        return None;
    }
    u64::from_str_radix(&hex, 16).ok()
}

#[cfg(windows)]
mod winsock {
    use super::*;
    use std::ffi::c_void;

    #[repr(C)]
    struct WsaData {
        version: u16,
        high_version: u16,
        max_sockets: u16,
        max_udp_dg: u16,
        vendor_info: *mut i8,
        description: [i8; 257],
        system_status: [i8; 129],
        max_scope_id: u16,
    }

    #[repr(C)]
    struct SockaddrBth {
        address_family: u16,
        bt_addr: u64,
        service_id: [u8; 16],
        port: u32,
    }

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAStartup(version_requested: u16, data: *mut WsaData) -> i32;
        fn WSASocketW(af: i32, ty: i32, protocol: i32, info: *mut c_void, group: u32, flags: u32) -> usize;
        fn connect(s: usize, name: *const u8, namelen: i32) -> i32;
        fn closesocket(s: usize) -> i32;
        fn WSAGetLastError() -> i32;
    }

    const INVALID_SOCKET: usize = !0usize;

    pub fn probe_l2cap_psm(bt_addr: u64, psm: u16) -> Result<(), i32> {
        // 0x0202 = Winsock 2.2
        let mut data: WsaData = unsafe { std::mem::zeroed() };
        let rc = unsafe { WSAStartup(0x0202, &mut data) };
        if rc != 0 {
            return Err(rc);
        }
        let sock = unsafe {
            WSASocketW(AF_BTH, SOCK_STREAM, BTHPROTO_L2CAP, std::ptr::null_mut(), 0, 0)
        };
        if sock == INVALID_SOCKET {
            return Err(unsafe { WSAGetLastError() });
        }
        let sa = SockaddrBth {
            address_family: AF_BTH as u16,
            bt_addr,
            service_id: [0u8; 16],
            port: psm as u32,
        };
        let rc = unsafe {
            connect(
                sock,
                &sa as *const SockaddrBth as *const u8,
                std::mem::size_of::<SockaddrBth>() as i32,
            )
        };
        let err = if rc != 0 { unsafe { WSAGetLastError() } } else { 0 };
        unsafe {
            closesocket(sock);
        }
        if rc == 0 { Ok(()) } else { Err(err) }
    }
}

/// Result of probing whether the AAP L2CAP channel can be opened on this machine.
#[derive(Debug, Clone)]
pub enum AapProbe {
    /// The channel opened (unexpected on stock Windows user mode).
    Reachable,
    /// Winsock rejected the BTH L2CAP socket (typical: 10043 WSAESOCKTNOSUPPORT /
    /// 10047 WSAEAFNOSUPPORT / 10013 access denied).
    Unreachable { wsa_error: i32, hint: String },
}

fn hint_for(wsa_error: i32) -> String {
    match wsa_error {
        10043 => "WSAESOCKTNOSUPPORT: Windows Winsock does not expose L2CAP PSM sockets in user mode; the AAP channel needs the optional kernel-driver route (see docs/WINDOWS_PORT.md)".to_string(),
        10047 => "WSAEAFNOSUPPORT: AF_BTH L2CAP is unavailable; the AAP channel needs the optional kernel-driver route (see docs/WINDOWS_PORT.md)".to_string(),
        10013 => "WSAEACCES: Bluetooth L2CAP access denied by the OS; run as a normal user and check Bluetooth is enabled".to_string(),
        10050 => "WSAENETDOWN: the Bluetooth L2CAP PSM socket is not available in user mode on this machine; the AAP channel needs the optional kernel-driver route (see docs/WINDOWS_PORT.md)".to_string(),
        10051 | 10065 => "Network/host unreachable: the AirPods are not connected over Bluetooth Classic on this PC".to_string(),
        10060 => "Timed out connecting to PSM 0x1001: the AirPods are connected for audio but did not open the AAP channel".to_string(),
        0 => "unknown Winsock failure".to_string(),
        other => format!("Winsock error {other}"),
    }
}

/// Probes L2CAP PSM 0x1001 on the given Bluetooth address. Blocking; call from
/// `spawn_blocking`. Never panics and never leaks the socket.
pub fn probe_aap(bt_addr: u64) -> AapProbe {
    #[cfg(windows)]
    {
        match winsock::probe_l2cap_psm(bt_addr, aap::AAP_PSM) {
            Ok(()) => AapProbe::Reachable,
            Err(e) => AapProbe::Unreachable { wsa_error: e, hint: hint_for(e) },
        }
    }
    #[cfg(not(windows))]
    {
        let _ = bt_addr;
        AapProbe::Unreachable { wsa_error: -1, hint: "non-Windows build".to_string() }
    }
}

/// Pure helper: the AAP frames sent immediately after a channel opens.
/// Kept here so the driver-backed implementation and packet-capture tests share
/// one source of truth with upstream `protocols::aap`.
pub fn aap_bootstrap_frames() -> Vec<Vec<u8>> {
    vec![
        aap::HANDSHAKE_RAW_BYTES.to_vec(),
        aap::SET_FEATURES_PRO2_BYTES.to_vec(),
        aap::subscribe_notifications_frame().encode(),
    ]
}

#[allow(dead_code)]
fn _unused(_: Ipv6Addr) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mac_addresses() {
        assert_eq!(parse_bt_address("AA:BB:CC:DD:EE:FF"), Some(0xAABBCCDDEEFF));
        assert_eq!(parse_bt_address("aa-bb-cc-dd-ee-ff"), Some(0xAABBCCDDEEFF));
        assert_eq!(parse_bt_address("nope"), None);
    }

    #[test]
    fn bootstrap_frames_have_aap_magic() {
        let frames = aap_bootstrap_frames();
        assert_eq!(frames.len(), 3);
        // Handshake request uses the 01 00 04 00 / 00 00 04 00 request magic as
        // documented in upstream PROTOCOLS.md; feature flags and subscribe use
        // the standard request magic.
        assert_eq!(frames[0], aap::HANDSHAKE_RAW_BYTES.to_vec());
        for f in &frames[1..] {
            assert_eq!(&f[..4], &[0x04, 0x00, 0x04, 0x00]);
        }
    }
}
