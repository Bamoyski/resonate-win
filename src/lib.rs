//! Windows GUI for Resonate: Bowers & Wilkins headphones and Apple AirPods Pro 3.
//!
//! The upstream vendor protocol codecs in [`protocols`] are vendored verbatim
//! from `caughtquick/resonate` (MIT). Everything else in this crate is the
//! Windows platform layer: WinRT GATT transport, registry-based audio-path
//! detection, GSMTC/media helpers and the in-process device manager that the
//! GUI drives.

pub mod audio;
pub mod bw_models;
pub mod feedback;
pub mod ipc;
pub mod manager;
pub mod protocols;
pub mod settings;
pub mod state;
pub mod transport;
pub mod update;
