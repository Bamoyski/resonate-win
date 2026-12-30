//! Transport layer for Windows.
//!
//! - [`bw_gatt`]: Bowers & Wilkins BLE RPC over WinRT GATT (via `bluest`).
//! - [`bt_classic`]: paired/connected Classic Bluetooth audio devices (AirPods).
//! - [`apple_ble`]: Apple BLE proximity-pairing advertisements (AirPods battery).
//! - [`l2cap`]: best-effort Apple AAP L2CAP (PSM `0x1001`) over Winsock `AF_BTH`.

pub mod apple_ble;
pub mod bt_classic;
pub mod bw_gatt;
pub mod l2cap;
