//! Persistent user settings stored at `%APPDATA%\resonate\settings.json`.
//!
//! Mirrors the subset of upstream `settings.rs` that applies to the Windows
//! port, plus a small alias map because BlueZ's `Alias` property does not exist
//! on Windows.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Smart auto-pause on ear removal (AirPods only; B&W firmware handles its own wear pause).
    pub auto_pause: bool,
    /// Start the daemon on user logon (installed via the Startup folder / Task Scheduler).
    pub verbose: bool,
    /// Preferred noise mode per device address for Apple devices when buds are out of ear.
    pub preferred_noise_mode: HashMap<String, String>,
    /// Windows-friendly local display-name overrides (per Bluetooth address / device id).
    pub device_aliases: HashMap<String, String>,
    /// Last selected headphone selector (name fragment / address).
    pub last_device: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            auto_pause: true,
            verbose: false,
            preferred_noise_mode: HashMap::new(),
            device_aliases: HashMap::new(),
            last_device: None,
        }
    }
}

impl Settings {
    pub fn path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("AppData\\Roaming")))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("resonate").join("settings.json")
    }

    pub fn load() -> Self {
        let path = Self::path();
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string());
        // Write-then-rename: a crash mid-write must not corrupt the settings file.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &path)
    }

    pub fn set_preferred_noise_mode(&mut self, address: &str, mode: &str) {
        self.preferred_noise_mode
            .insert(address.to_string(), mode.to_string());
    }

    pub fn preferred_noise_mode(&self, address: &str) -> Option<&str> {
        self.preferred_noise_mode.get(address).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_settings() {
        let mut s = Settings::default();
        s.set_preferred_noise_mode("AA:BB:CC:DD:EE:FF", "anc");
        s.auto_pause = false;
        let text = serde_json::to_string(&s).unwrap();
        let back: Settings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.preferred_noise_mode("AA:BB:CC:DD:EE:FF"), Some("anc"));
        assert!(!back.auto_pause);
    }
}
