//! Windows port of Resonate: Bluetooth headphone daemon and CLI for
//! Bowers & Wilkins Px7 S2e and Apple AirPods Pro 3.
//!
//! The upstream vendor protocol codecs in [`protocols`] are vendored verbatim
//! from `caughtquick/resonate` (MIT). Everything else in this crate is the
//! Windows platform layer: WinRT GATT transport, named-pipe IPC, registry-based
//! audio-path detection, GSMTC/media helpers and the CLI/daemon entrypoints.

pub mod audio;
pub mod bw_models;
pub mod cli;
pub mod ipc;
pub mod manager;
pub mod protocols;
pub mod settings;
pub mod state;
pub mod transport;
