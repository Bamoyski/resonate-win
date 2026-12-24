//! Runtime state shared by the Windows CLI and daemon.

use serde_json::{Value, json};

/// In-memory snapshot of the active headphone telemetry and feature configurations.
///
/// Mirrors upstream `resonate::dbus_service::ResonateState` field-for-field, with the
/// Windows-only `audio_path` / `audio_detail` additions.
#[derive(Debug, Clone, Default)]
pub struct ResonateState {
    pub connected: bool,
    pub connection_state: String,
    pub device_name: String,
    pub model_name: String,
    pub vendor: String,
    pub battery_percent: i32,
    pub battery_left: i32,
    pub battery_right: i32,
    pub battery_case: i32,
    pub is_charging: bool,
    pub noise_mode: String,
    pub ear_detection: bool,
    pub auto_pause: bool,
    pub in_ear: bool,
    pub in_ear_primary: String,
    pub in_ear_secondary: String,
    pub conv_aware: bool,
    pub mic_mode: String,
    pub one_bud_anc: bool,
    pub chime_volume: i32,
    pub standby_minutes: i32,
    pub equalizer_preset: String,
    pub audio_sink: String,
    pub wear_sensitivity: i32,
    pub action_button: String,
    pub bw_eq_mode: String,
    pub bw_bass: Option<i32>,
    pub bw_treble: Option<i32>,
    pub bw_eq_bands: Option<Vec<i32>>,
    /// Resolved B&W protocol class: `"original_px8"`, `"five_band"`, `"in_ear"`, or `""` (not B&W).
    pub bw_class: String,
    /// Headphone software/firmware version as reported by the device, or `""` if unknown.
    pub bw_firmware: String,
    /// Windows audio path: `"bt_a2dp"`, `"usb_audio"`, `"analog"`, `"disconnected"`.
    pub audio_path: String,
    /// Extra human detail for the audio path (endpoint name, mix format, or note).
    pub audio_detail: String,
    /// One-line description of the last unsolicited headphone event (e.g. a button press).
    pub event_text: String,
    /// Monotonic counter bumped with every `event_text`, so a poller never misses one.
    pub event_seq: u64,
}

impl ResonateState {
    fn opt_int(v: i32) -> Value {
        if v >= 0 { Value::from(v) } else { Value::Null }
    }

    /// Serializes the state in the same JSON shape upstream emits over D-Bus.
    pub fn to_json_pretty(&self) -> String {
        let s = self;
        serde_json::to_string_pretty(&json!({
            "connected": s.connected,
            "connectionState": s.connection_state,
            "deviceName": s.device_name,
            "modelName": s.model_name,
            "vendor": s.vendor,
            "batteryPercent": Self::opt_int(s.battery_percent),
            "batteryLeft": Self::opt_int(s.battery_left),
            "batteryRight": Self::opt_int(s.battery_right),
            "batteryCase": Self::opt_int(s.battery_case),
            "isCharging": s.is_charging,
            "noiseMode": s.noise_mode,
            "audioSink": s.audio_sink,
            "audioPath": s.audio_path,
            "audioDetail": s.audio_detail,
            "earDetection": s.ear_detection,
            "autoPause": s.auto_pause,
            "inEar": s.in_ear,
            "inEarPrimary": s.in_ear_primary,
            "inEarSecondary": s.in_ear_secondary,
            "wearSensitivity": Self::opt_int(s.wear_sensitivity),
            "conversationAwareness": s.conv_aware,
            "micMode": s.mic_mode,
            "oneBudAnc": s.one_bud_anc,
            "chimeVolume": s.chime_volume,
            "standbyMinutes": s.standby_minutes,
            "actionButton": if s.action_button.is_empty() { "anc" } else { s.action_button.as_str() },
            "equalizerPreset": s.equalizer_preset,
            "bwEqMode": s.bw_eq_mode,
            "bwBass": s.bw_bass,
            "bwTreble": s.bw_treble,
            "bwEqBands": s.bw_eq_bands,
            "bwClass": s.bw_class,
            "bwFirmware": s.bw_firmware,
            "eventText": s.event_text,
            "eventSeq": s.event_seq,
        }))
        .unwrap_or_else(|_| "{}".to_string())
    }

    /// Compact single-line status JSON used by `watch --format raw`.
    pub fn to_json_compact(&self) -> String {
        let v: Value = serde_json::from_str(&self.to_json_pretty()).unwrap_or(Value::Null);
        v.to_string()
    }
}
