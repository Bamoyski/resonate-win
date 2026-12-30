//! Audio-path detection and auto-pause coordination for Windows.
//!
//! Windows does not expose a single "is this headphone on USB or Bluetooth"
//! flag, so we inspect the MMDevices render endpoint registry plus the USB
//! device tree. The active path is modelled as [`AudioPath`] and is completely
//! independent of the BLE control channel: BLE stays up while audio flows over
//! USB-C, A2DP, or not at all (passive 3.5 mm analog means the radio is off, so
//! BLE cannot be reached; see [`AudioPath::Analog`]).

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

/// How the headphone is currently receiving audio on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioPath {
    /// Bluetooth A2DP (wireless).
    BtA2dp,
    /// USB-C audio interface (wired, headphone powered, BLE control still works).
    UsbAudio,
    /// 3.5 mm analog cable. Passive: the headphone is powered off, so BLE is down.
    Analog,
    /// No audio path could be identified.
    Disconnected,
}

impl AudioPath {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BtA2dp => "bt_a2dp",
            Self::UsbAudio => "usb_audio",
            Self::Analog => "analog",
            Self::Disconnected => "disconnected",
        }
    }

    /// True when the headphone is powered and the BLE control channel is expected
    /// to be reachable on this path (everything except passive analog/disconnected).
    pub fn supports_ble_control(&self) -> bool {
        matches!(self, Self::BtA2dp | Self::UsbAudio)
    }

    /// True when the BLE GATT control channel is the only vendor link and the
    /// headphone exposes its full feature set (multipoint hidden when wired).
    pub fn is_wired(&self) -> bool {
        matches!(self, Self::UsbAudio | Self::Analog)
    }
}

/// A Windows audio render endpoint discovered in the MMDevices registry.
#[derive(Debug, Clone, Serialize)]
pub struct AudioEndpoint {
    pub id: String,
    pub friendly_name: String,
    pub device_desc: String,
    /// `DeviceState` DWORD from the registry: 1 = active, 2 = disabled, 4 = not present, 8 = unplugged.
    pub state: u32,
    /// Parsed `WAVEFORMATEX` for WASAPI shared-mode mix format, when present.
    pub mix_format: Option<MixFormat>,
    /// True when a USB device matching the headphone was found in the USB enum tree.
    pub usb_backed: bool,
}

impl AudioEndpoint {
    pub fn is_active(&self) -> bool {
        self.state == 1
    }

    pub fn mix_format_string(&self) -> String {
        match &self.mix_format {
            Some(f) => format!(
                "{} Hz, {} ch, {} bit ({} bytes/frame, tag 0x{:04X})",
                f.sample_rate, f.channels, f.bits_per_sample, f.block_align, f.format_tag
            ),
            None => "mix format unavailable (endpoint has no DeviceFormat property)".to_string(),
        }
    }
}

/// Subset of `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` needed to describe the mix format.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct MixFormat {
    pub format_tag: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub avg_bytes_per_sec: u32,
    pub block_align: u16,
    pub bits_per_sample: u16,
}

impl MixFormat {
    pub fn parse_wave_format_ex(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 16 {
            return None;
        }
        let u16_at = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]);
        let u32_at = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
        let parse_at = |o: usize| -> Option<Self> {
            if o + 16 > bytes.len() {
                return None;
            }
            let f = Self {
                format_tag: u16_at(o),
                channels: u16_at(o + 2),
                sample_rate: u32_at(o + 4),
                avg_bytes_per_sec: u32_at(o + 8),
                block_align: u16_at(o + 12),
                bits_per_sample: u16_at(o + 14),
            };
            // Sanity-check against real-world WAVEFORMATEX(WAVE_FORMAT_EXTENSIBLE) values.
            let tag_ok = matches!(f.format_tag, 1 | 3 | 0xFFFE | 0x0055 | 0x0092 | 0x0161 | 0x0162 | 0x0164);
            let range_ok = (1..=16).contains(&f.channels)
                && (4000..=768_000).contains(&f.sample_rate)
                && f.block_align >= 2
                && f.avg_bytes_per_sec >= 8000
                && matches!(f.bits_per_sample, 8 | 16 | 20 | 24 | 32 | 64);
            (tag_ok && range_ok).then_some(f)
        };
        // The MMDevices registry value with the DeviceFormat property key is not
        // always a bare WAVEFORMATEX: on current Windows 11 it carries an 8-byte
        // blob header before WAVEFORMATEXTENSIBLE (observed on Px7 S2e USB-C:
        // `41 00 00 00 01 00 00 00` then `FE FF 02 00 80 BB 00 00 ...`).
        if let Some(f) = parse_at(0) {
            return Some(f);
        }
        for off in (2..=32).step_by(2) {
            if let Some(f) = parse_at(off) {
                return Some(f);
            }
        }
        None
    }
}

/// Result of one audio-path detection pass.
#[derive(Debug, Clone)]
pub struct AudioPathReport {
    pub path: AudioPath,
    pub detail: String,
    pub sink_name: String,
    pub endpoint: Option<AudioEndpoint>,
}

fn name_tokens(device_name: &str) -> Vec<String> {
    let lower = device_name.to_ascii_lowercase();
    let mut tokens: Vec<String> = ["px7", "px8", "pi7", "pi8", "bowers", "b&w", "airpods", "beats", "bose", "wh-1000", "momentum"]
        .iter()
        .filter(|t| lower.contains(**t))
        .map(|t| (*t).to_string())
        .collect();
    // The Px7 S2e advertises its BLE control service as `LE_BWHP`; map that alias to
    // the names Windows uses for its audio endpoint / USB device ("Bowers & Wilkins Px7 S2").
    if lower.contains("bwhp") {
        for t in ["bowers", "wilkins", "px7"] {
            if !tokens.iter().any(|x| x == t) {
                tokens.push(t.to_string());
            }
        }
    }
    // Add the longest alphabetic word (e.g. the model name) for generic matching.
    if let Some(word) = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() >= 4 && !matches!(*w, "headphones" | "headphone" | "stereo" | "hands" | "free"))
        .max_by_key(|w| w.len())
    {
        if !tokens.iter().any(|t| t == word) {
            tokens.push(word.to_string());
        }
    }
    tokens
}

fn name_matches(haystack: &str, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return false;
    }
    let lower = haystack.to_ascii_lowercase();
    tokens.iter().any(|t| lower.contains(t))
}

#[cfg(windows)]
pub(crate) mod winreg {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_DWORD, REG_SZ, RegCloseKey,
        RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, RegQueryInfoKeyW,
    };

    pub struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn open(path: &str) -> Option<Key> {
        let w = wide(path);
        let mut h: HKEY = std::ptr::null_mut();
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                w.as_ptr(),
                0,
                KEY_READ | KEY_WOW64_64KEY,
                &mut h,
            )
        };
        if rc == ERROR_SUCCESS { Some(Key(h)) } else { None }
    }

    pub fn subkeys(key: &Key) -> Vec<String> {
        let mut out = Vec::new();
        let mut index = 0u32;
        loop {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let rc = unsafe {
                RegEnumKeyExW(
                    key.0,
                    index,
                    buf.as_mut_ptr(),
                    &mut len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
            index += 1;
        }
        out
    }

    pub fn raw_value(key: &Key, name: &str) -> Option<(u32, Vec<u8>)> {
        let w = wide(name);
        let mut ty = 0u32;
        let mut len = 0u32;
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                w.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u8; len as usize + 2];
        let mut len2 = buf.len() as u32;
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                w.as_ptr(),
                std::ptr::null_mut(),
                &mut ty,
                buf.as_mut_ptr(),
                &mut len2,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        buf.truncate(len2 as usize);
        Some((ty, buf))
    }

    pub fn string_value(key: &Key, name: &str) -> Option<String> {
        let (ty, buf) = raw_value(key, name)?;
        if ty != REG_SZ && ty != windows_sys::Win32::System::Registry::REG_EXPAND_SZ {
            return None;
        }
        let words: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&c| c != 0)
            .collect();
        if words.is_empty() {
            None
        } else {
            Some(String::from_utf16_lossy(&words))
        }
    }

    pub fn dword_value(key: &Key, name: &str) -> Option<u32> {
        let (ty, buf) = raw_value(key, name)?;
        if ty != REG_DWORD || buf.len() < 4 {
            return None;
        }
        Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
    }

    pub fn bytes_value(key: &Key, name: &str) -> Option<Vec<u8>> {
        raw_value(key, name).map(|(_, b)| b)
    }

    #[allow(dead_code)]
    pub fn value_count(key: &Key) -> u32 {
        let mut count = 0u32;
        let rc = unsafe {
            RegQueryInfoKeyW(
                key.0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut count,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc == ERROR_SUCCESS { count } else { 0 }
    }
}

/// Media control abstraction used by the auto-pause coordinator.
/// On Windows this is a best-effort media-key injector so we do not need to
/// link against every player's transport controls.
pub struct MediaController;

impl MediaController {
    /// Sends a VK_MEDIA_PLAY_PAUSE (0xB3) keystroke through PowerShell.
    pub async fn toggle_play_pause() -> bool {
        #[cfg(windows)]
        {
            let script = "(New-Object -ComObject WScript.Shell).SendKeys([char]179)";
            let status = tokio::process::Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
            matches!(status, Ok(s) if s.success())
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Pauses playback (assumes media was playing) and returns the synthetic player id.
    pub async fn pause_all_playing() -> Vec<String> {
        if Self::toggle_play_pause().await {
            vec!["windows-media-session".to_string()]
        } else {
            Vec::new()
        }
    }

    pub async fn resume_players(players: &[String]) -> usize {
        if players.is_empty() {
            return 0;
        }
        if Self::toggle_play_pause().await { 1 } else { 0 }
    }
}

/// Action decision returned by the auto-pause state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoPauseAction {
    None,
    Pause,
    Resume(Vec<String>),
}

/// State coordinator for smart auto-pause / auto-resume transitions.
///
/// Ported from upstream `audio::AutoPauseCoordinator` (pure state machine).
/// For Bowers & Wilkins headphones the coordinator is intentionally kept
/// **disabled**: the Px7 S2e firmware already pauses/resumes on its own wear
/// sensor, and injecting a second media-key pause would immediately undo the
/// firmware's pause (double-fire). See [`crate::manager::DeviceManager::auto_pause_supported`].
pub struct AutoPauseCoordinator {
    pub enabled: bool,
    pub prev_in_ear_count: Option<usize>,
    pub paused_players: Vec<String>,
    pub paused_at: Option<Instant>,
    pub max_resume_delay: Duration,
    pub debounce_delay: Duration,
    pub pause_generation: u64,
}

impl AutoPauseCoordinator {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            prev_in_ear_count: None,
            paused_players: Vec::new(),
            paused_at: None,
            max_resume_delay: Duration::from_secs(600),
            debounce_delay: Duration::from_millis(400),
            pause_generation: 0,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.paused_players.clear();
            self.paused_at = None;
            self.pause_generation = self.pause_generation.wrapping_add(1);
        }
    }

    pub fn reset(&mut self) {
        self.prev_in_ear_count = None;
        self.paused_players.clear();
        self.paused_at = None;
        self.pause_generation = self.pause_generation.wrapping_add(1);
    }

    pub fn get_paused_players(&self) -> &[String] {
        &self.paused_players
    }

    /// Pure transition evaluator (identical semantics to upstream).
    pub fn evaluate_ear_transition(
        &mut self,
        current_count: usize,
        both_in_case: bool,
    ) -> AutoPauseAction {
        if !self.enabled {
            self.prev_in_ear_count = Some(current_count);
            return AutoPauseAction::None;
        }

        let prev = match self.prev_in_ear_count {
            Some(c) => c,
            None => {
                self.prev_in_ear_count = Some(current_count);
                return AutoPauseAction::None;
            }
        };

        let mut action = AutoPauseAction::None;

        if both_in_case {
            self.pause_generation = self.pause_generation.wrapping_add(1);
            self.paused_players.clear();
            self.paused_at = None;
            self.prev_in_ear_count = Some(current_count);
            return AutoPauseAction::Pause;
        }

        if current_count < prev {
            self.pause_generation = self.pause_generation.wrapping_add(1);
            if self.paused_players.is_empty() {
                action = AutoPauseAction::Pause;
            }
        } else if current_count > prev {
            self.pause_generation = self.pause_generation.wrapping_add(1);
            if !self.paused_players.is_empty() {
                let can_resume = self
                    .paused_at
                    .is_some_and(|t| t.elapsed() <= self.max_resume_delay);
                let players = std::mem::take(&mut self.paused_players);
                self.paused_at = None;
                if can_resume {
                    action = AutoPauseAction::Resume(players);
                }
            }
        }

        self.prev_in_ear_count = Some(current_count);
        action
    }

    /// Handles an in-ear telemetry update from AirPods (debounced, Windows media keys).
    pub async fn on_ear_status_update(
        coord_mutex: Arc<Mutex<Self>>,
        in_ear: crate::protocols::aap::InEarStatus,
    ) {
        let current_count = in_ear.in_ear_count();
        let both_in_case = in_ear.are_both_in_case();

        let (action, generation, debounce) = {
            let mut coord = coord_mutex.lock().await;
            let action = coord.evaluate_ear_transition(current_count, both_in_case);
            let generation = coord.pause_generation;
            let debounce = coord.debounce_delay;
            (action, generation, debounce)
        };

        match action {
            AutoPauseAction::Pause => {
                if both_in_case {
                    let paused = MediaController::pause_all_playing().await;
                    if !paused.is_empty() {
                        println!("Smart Auto-Pause: Earbuds placed in case. Paused media.");
                    }
                } else {
                    let coord_clone = coord_mutex.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(debounce).await;
                        let mut coord = coord_clone.lock().await;
                        if coord.pause_generation == generation && coord.paused_players.is_empty() {
                            let paused = MediaController::pause_all_playing().await;
                            if !paused.is_empty() {
                                println!("Smart Auto-Pause: Earbud removal detected. Paused media.");
                                coord.paused_players = paused;
                                coord.paused_at = Some(Instant::now());
                            }
                        }
                    });
                }
            }
            AutoPauseAction::Resume(players) => {
                let resumed = MediaController::resume_players(&players).await;
                println!("Smart Auto-Pause: Earbud re-inserted. Resumed {} session(s)", resumed);
            }
            AutoPauseAction::None => {}
        }
    }
}

/// Scans the Windows registry for audio render endpoints and USB audio devices.
#[cfg(windows)]
fn scan_render_endpoints(tokens: &[String]) -> (Vec<AudioEndpoint>, bool) {
    use winreg as reg;

    const MM_RENDER: &str =
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render";
    const PKEY_FRIENDLY_NAME: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},6";
    const PKEY_DEVICE_DESC: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";
    const PKEY_DEVICE_FORMAT: &str = "{f19f064d-082c-4e27-bc73-6882a1bb8e4c},0";

    // 1. USB device tree: a matching USB device entry exists (e.g. Px7 S2e USB audio).
    // NOTE: the enum tree keeps entries for unplugged devices forever, so this is
    // only a hint - step 2 decides whether the device is actually present.
    let mut usb_enum_match = false;
    if let Some(usb_key) = reg::open(r"SYSTEM\CurrentControlSet\Enum\USB") {
        'outer: for vid in reg::subkeys(&usb_key) {
            let Some(vid_key) = reg::open(&format!(r"SYSTEM\CurrentControlSet\Enum\USB\{vid}")) else {
                continue;
            };
            for inst in reg::subkeys(&vid_key) {
                let Some(inst_key) =
                    reg::open(&format!(r"SYSTEM\CurrentControlSet\Enum\USB\{vid}\{inst}"))
                else {
                    continue;
                };
                let mut hay = String::new();
                for value_name in ["FriendlyName", "DeviceDesc", "Mfg"] {
                    if let Some(s) = reg::string_value(&inst_key, value_name) {
                        hay.push(' ');
                        hay.push_str(&s);
                    }
                }
                if name_matches(&hay, tokens) {
                    usb_enum_match = true;
                    break 'outer;
                }
            }
        }
    }

    // 2. Render endpoints.
    let mut endpoints = Vec::new();
    let Some(root) = reg::open(MM_RENDER) else {
        return (endpoints, false);
    };
    for id in reg::subkeys(&root) {
        let base = format!(r"{MM_RENDER}\{id}");
        let Some(ep_key) = reg::open(&base) else { continue };
        let state = reg::dword_value(&ep_key, "DeviceState").unwrap_or(0);
        let Some(props) = reg::open(&format!(r"{base}\Properties")) else {
            continue;
        };
        let friendly_name = reg::string_value(&props, PKEY_FRIENDLY_NAME).unwrap_or_default();
        let device_desc = reg::string_value(&props, PKEY_DEVICE_DESC).unwrap_or_default();
        let mix_format = reg::bytes_value(&props, PKEY_DEVICE_FORMAT)
            .and_then(|b| MixFormat::parse_wave_format_ex(&b));
        let hay = format!("{friendly_name} {device_desc}");
        // Keep endpoints belonging to the headphone (name match), or all active
        // endpoints when we could not derive any token at all.
        let keep = if tokens.is_empty() {
            // Unknown device name: never claim arbitrary endpoints (that produced
            // false "bt_a2dp via High Definition Audio Device" before connect).
            false
        } else {
            name_matches(&hay, tokens)
        };
        if keep {
            endpoints.push(AudioEndpoint {
                id,
                friendly_name,
                device_desc,
                state,
                mix_format,
                usb_backed: false,
            });
        }
    }
    // A stale USB enum entry plus an unplugged/not-present endpoint (state 4 or 8)
    // must not be reported as wired USB audio.
    let endpoint_present = endpoints.iter().any(|e| e.state != 4 && e.state != 8);
    let usb_present = usb_enum_match && endpoint_present;
    for endpoint in &mut endpoints {
        endpoint.usb_backed = usb_present;
    }
    (endpoints, usb_present)
}

#[cfg(not(windows))]
fn scan_render_endpoints(_tokens: &[String]) -> (Vec<AudioEndpoint>, bool) {
    (Vec::new(), false)
}

fn looks_like_bw_hint(text: &str) -> bool {
    let n: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    n.contains("bowerswilkins")
        || n.contains("bowers")
        || ["px7", "px8", "pi5", "pi6", "pi7", "pi8"]
            .iter()
            .any(|p| n.contains(p))
}

/// Names of Windows render endpoints and USB audio devices that look like
/// Bowers & Wilkins hardware. Used only as a model-name hint: the BLE
/// advertisement is often the generic `LE_BWHP`, while Windows' audio endpoint
/// names usually carry the model (e.g. `Speakers (Bowers & Wilkins Px7 S2)`).
pub fn bw_endpoint_hints() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    #[cfg(windows)]
    {
        use winreg as reg;
        const MM_RENDER: &str =
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render";
        const PKEY_FRIENDLY_NAME: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},6";
        const PKEY_DEVICE_DESC: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";
        let mut push = |s: String| {
            if looks_like_bw_hint(&s) && !out.iter().any(|x| x == &s) {
                out.push(s);
            }
        };
        if let Some(root) = reg::open(MM_RENDER) {
            for id in reg::subkeys(&root) {
                let base = format!(r"{MM_RENDER}\{id}");
                if let Some(props) = reg::open(&format!(r"{base}\Properties")) {
                    for key in [PKEY_FRIENDLY_NAME, PKEY_DEVICE_DESC] {
                        if let Some(s) = reg::string_value(&props, key) {
                            push(s);
                        }
                    }
                }
            }
        }
        if let Some(usb_key) = reg::open(r"SYSTEM\CurrentControlSet\Enum\USB") {
            for vid in reg::subkeys(&usb_key) {
                let Some(vid_key) =
                    reg::open(&format!(r"SYSTEM\CurrentControlSet\Enum\USB\{vid}"))
                else {
                    continue;
                };
                for inst in reg::subkeys(&vid_key) {
                    let Some(inst_key) =
                        reg::open(&format!(r"SYSTEM\CurrentControlSet\Enum\USB\{vid}\{inst}"))
                    else {
                        continue;
                    };
                    for value_name in ["FriendlyName", "DeviceDesc"] {
                        if let Some(s) = reg::string_value(&inst_key, value_name) {
                            push(s);
                        }
                    }
                }
            }
        }
    }
    out
}

/// Determines the current audio path for the named headphone.
///
/// `bt_transport_connected` is the link state reported by the Bluetooth stack
/// (or `true` when a BLE GATT control session is up). USB audio takes
/// precedence over A2DP when a matching USB device is enumerated.
pub fn detect_audio_path(device_name: &str, bt_transport_connected: bool) -> AudioPathReport {
    let tokens = name_tokens(device_name);
    let (endpoints, usb_present) = scan_render_endpoints(&tokens);

    let matching_active: Vec<&AudioEndpoint> = endpoints.iter().filter(|e| e.is_active()).collect();

    if usb_present {
        if let Some(ep) = matching_active.first() {
            return AudioPathReport {
                path: AudioPath::UsbAudio,
                detail: format!("USB-C audio via '{}'; WASAPI mix format {}", ep.friendly_name, ep.mix_format_string()),
                sink_name: ep.friendly_name.clone(),
                endpoint: Some((*ep).clone()),
            };
        }
        return AudioPathReport {
            path: AudioPath::UsbAudio,
            detail: "USB audio device enumerated (endpoint not yet active); BLE control remains independent".to_string(),
            sink_name: String::new(),
            endpoint: matching_active.first().map(|e| (*e).clone()),
        };
    }

    if let Some(ep) = matching_active.first() {
        return AudioPathReport {
            path: AudioPath::BtA2dp,
            detail: format!("Bluetooth A2DP via '{}'", ep.friendly_name),
            sink_name: ep.friendly_name.clone(),
            endpoint: Some((*ep).clone()),
        };
    }

    if bt_transport_connected {
        return AudioPathReport {
            path: AudioPath::BtA2dp,
            detail: "Bluetooth link up (no active render endpoint matched by name)".to_string(),
            sink_name: String::new(),
            endpoint: None,
        };
    }

    AudioPathReport {
        path: AudioPath::Disconnected,
        detail: "No matching render endpoint and no Bluetooth link (passive 3.5 mm analog is undetectable on Windows: the radio is off)".to_string(),
        sink_name: String::new(),
        endpoint: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocols::aap::{EarStatus, InEarStatus};

    #[test]
    fn test_auto_pause_dual_earbuds_removal_and_resume() {
        let mut coord = AutoPauseCoordinator::new(true);
        assert_eq!(coord.evaluate_ear_transition(2, false), AutoPauseAction::None);
        assert_eq!(coord.evaluate_ear_transition(1, false), AutoPauseAction::Pause);
        coord.paused_players.push("org.mpris.MediaPlayer2.spotify".to_string());
        coord.paused_at = Some(Instant::now());
        assert_eq!(
            coord.evaluate_ear_transition(2, false),
            AutoPauseAction::Resume(vec!["org.mpris.MediaPlayer2.spotify".to_string()])
        );
        assert!(coord.paused_players.is_empty());
        assert!(coord.paused_at.is_none());
    }

    #[test]
    fn test_auto_pause_both_in_case_clears_resume() {
        let mut coord = AutoPauseCoordinator::new(true);
        coord.evaluate_ear_transition(2, false);
        coord.evaluate_ear_transition(1, false);
        coord.paused_players.push("spotify".to_string());
        coord.paused_at = Some(Instant::now());
        assert_eq!(coord.evaluate_ear_transition(0, true), AutoPauseAction::Pause);
        assert!(coord.paused_players.is_empty());
        assert_eq!(coord.evaluate_ear_transition(2, false), AutoPauseAction::None);
    }

    #[test]
    fn test_auto_pause_disabled_does_nothing() {
        let mut coord = AutoPauseCoordinator::new(false);
        coord.evaluate_ear_transition(2, false);
        assert_eq!(coord.evaluate_ear_transition(1, false), AutoPauseAction::None);
    }

    #[test]
    fn test_auto_pause_timeout_expires() {
        let mut coord = AutoPauseCoordinator::new(true);
        coord.max_resume_delay = Duration::from_millis(50);
        coord.evaluate_ear_transition(2, false);
        coord.evaluate_ear_transition(1, false);
        coord.paused_players.push("spotify".to_string());
        coord.paused_at = Some(Instant::now() - Duration::from_millis(100));
        assert_eq!(coord.evaluate_ear_transition(2, false), AutoPauseAction::None);
        assert!(coord.paused_players.is_empty());
    }

    #[test]
    fn test_in_ear_status_integration_helpers() {
        let status = InEarStatus { primary: EarStatus::InEar, secondary: EarStatus::OutOfEar };
        assert_eq!(status.in_ear_count(), 1);
        assert!(!status.are_both_in_case());
        let in_case = InEarStatus { primary: EarStatus::InCase, secondary: EarStatus::InCase };
        assert!(in_case.are_both_in_case());
    }

    #[test]
    fn test_mix_format_parse() {
        // PCM, 2 ch, 48000 Hz, 24-bit in 32-bit container? Classic 16-bit example.
        let mut b = Vec::new();
        b.extend_from_slice(&1u16.to_le_bytes()); // PCM
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&48000u32.to_le_bytes());
        b.extend_from_slice(&192000u32.to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(&16u16.to_le_bytes());
        let f = MixFormat::parse_wave_format_ex(&b).unwrap();
        assert_eq!(f.sample_rate, 48000);
        assert_eq!(f.channels, 2);
        assert_eq!(f.bits_per_sample, 16);

        // Real Windows 11 registry value captured from a wired Px7 S2e USB-C endpoint:
        // 8-byte blob header, then WAVEFORMATEXTENSIBLE (48 kHz, 2 ch, 24-bit, tag 0xFFFE).
        let real: [u8; 48] = [
            0x41, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xFE, 0xFF, 0x02, 0x00, 0x80, 0xBB,
            0x00, 0x00, 0x00, 0x65, 0x04, 0x00, 0x06, 0x00, 0x18, 0x00, 0x16, 0x00, 0x18, 0x00,
            0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00,
            0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
        ];
        let f = MixFormat::parse_wave_format_ex(&real).unwrap();
        assert_eq!(f.format_tag, 0xFFFE);
        assert_eq!(f.channels, 2);
        assert_eq!(f.sample_rate, 48000);
        assert_eq!(f.bits_per_sample, 24);
        assert_eq!(f.block_align, 6);
        assert_eq!(f.avg_bytes_per_sec, 288000);
    }

    #[test]
    fn test_audio_path_helpers() {
        assert!(AudioPath::UsbAudio.supports_ble_control());
        assert!(!AudioPath::Analog.supports_ble_control());
        assert!(AudioPath::UsbAudio.is_wired());
        assert!(!AudioPath::BtA2dp.is_wired());
    }
}
