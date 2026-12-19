//! Transport layer for Windows.
//!
//! - [`bw_gatt`]: Bowers & Wilkins BLE RPC over WinRT GATT (via `bluest`).
//! - [`l2cap`]: best-effort Apple AAP L2CAP (PSM `0x1001`) over Winsock `AF_BTH`.

pub mod bw_gatt;
pub mod l2cap;
