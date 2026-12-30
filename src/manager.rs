//! Windows device manager: Bowers & Wilkins Px7 S2e control over BLE GATT,
//! AirPods Pro 3 discovery/probing, audio-path tracking and IPC command dispatch.
//!
//! Protocol codecs live untouched in [`crate::protocols`]. This module replaces
//! upstream `manager.rs` (BlueZ + D-Bus) with the WinRT transport and adds the
//! wired/wireless rules for the Px7 S2e:
//!
//! * BLE GATT control is independent of the audio path.
//! * ANC never uses wire value `0` on the Px7 S2e (profile `OriginalPx8`: 1/2/3).
//! * 5-band EQ commands are never sent to the Px7 S2e (2-band bass/treble only).
//! * Every setter is confirmed by a read-back GET, retrying error 3.
//! * The Windows auto-pause coordinator is disabled for B&W (firmware handles it).
//! * Multipoint is hidden/rejected when a wired audio path is active.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::audio::{self, AudioPath, AutoPauseCoordinator};
use crate::bw_models::{
    BwModelClass, EqPlan, anc_wire_is_allowed, explicit_model_hint, plan_eq_args, resolve_from_hints,
};
use crate::ipc::{Request, Response};
use crate::protocols::bw::{
    BWRPC, BWRPCCommand, BWRPCMessage, BWRPCatalog, BwAncMode, BwAncWireProfile, BwPairedDevice,
    decode_paired_device, decode_software_version, format_bw_5band, format_bw_tone,
    parse_bw_action_button, parse_bw_paired_count, parse_bw_wear_sensitivity,
};
use crate::settings::Settings;
use crate::state::ResonateState;
use crate::transport::apple_ble::{self, AppleProximity};
use crate::transport::bw_gatt::{self, BwDeviceInfo, BwSession};
use crate::transport::l2cap::{self, AapProbe};
use crate::transport::bt_classic;

const REPLY_TIMEOUT: Duration = Duration::from_millis(1800);
const GET_TIMEOUT: Duration = Duration::from_millis(1500);
const READBACK_DELAY: Duration = Duration::from_millis(250);

/// Normalizes a name for model checks.
fn norm_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// The Px7 S2e advertises its control GATT service as `LE_BWHP`, so treat that
/// alias (and any `BWHP` name) as Px7 S2e-class hardware.
pub fn is_bwhp_alias(name: &str) -> bool {
    norm_name(name).contains("bwhp")
}

/// True for Px7 S2 / Px7 S2e class devices (the target hardware), including the
/// `LE_BWHP` BLE advertising name.
pub fn is_px7_s2e_model(name: &str) -> bool {
    let n = norm_name(name);
    n.contains("px7s2") || n.contains("px7s2e") || n.contains("bwhp")
}

/// Maps a raw BLE advertising name to a friendly label. `LE_BWHP` is a generic
/// alias shared by several B&W models, so the resolved marketing name is filled
/// in after connecting (see `connect_bw` / `bw_models`).
pub fn friendly_device_name(raw: &str) -> String {
    if is_bwhp_alias(raw) {
        "Bowers & Wilkins headphone (LE_BWHP)".to_string()
    } else {
        raw.to_string()
    }
}

/// True for Apple audio products.
pub fn is_apple_model(name: &str) -> bool {
    crate::transport::bt_classic::is_apple_name(name)
}

/// Display name for an AirPods session: drops the Windows " - Find My" suffix.
fn apple_display_name(name: &str) -> String {
    let trimmed = name.trim();
    let without = trimmed
        .strip_suffix(" - Find My")
        .or_else(|| trimmed.strip_suffix(" – Find My"))
        .unwrap_or(trimmed)
        .trim();
    if without.is_empty() { trimmed.to_string() } else { without.to_string() }
}

fn apple_names_match(a: &str, b: &str) -> bool {
    let na = norm_name(&apple_display_name(a));
    let nb = norm_name(&apple_display_name(b));
    !na.is_empty() && !nb.is_empty() && (na == nb || na.contains(&nb) || nb.contains(&na))
}

/// Copies an AirPods BLE proximity sample into the shared state. `None` resets
/// the battery fields to "unknown" (JSON null, no battery ring).
fn apply_apple_proximity(s: &mut ResonateState, prox: Option<AppleProximity>) {
    let Some(p) = prox else {
        s.battery_percent = -1;
        s.battery_left = -1;
        s.battery_right = -1;
        s.battery_case = -1;
        s.is_charging = false;
        s.in_ear = false;
        s.in_ear_primary.clear();
        s.in_ear_secondary.clear();
        return;
    };
    s.battery_left = p.left;
    s.battery_right = p.right;
    s.battery_case = p.case;
    let buds = [p.left, p.right].into_iter().filter(|v| *v >= 0).min();
    s.battery_percent = buds.unwrap_or(p.case);
    s.is_charging = p.left_charging || p.right_charging || p.case_charging;
    s.in_ear = p.left_in_ear || p.right_in_ear;
    s.in_ear_primary = if p.left_in_ear && p.right_in_ear {
        "both".to_string()
    } else if p.left_in_ear {
        "left".to_string()
    } else if p.right_in_ear {
        "right".to_string()
    } else {
        String::new()
    };
    s.in_ear_secondary.clear();
}

/// True when the command is one of the 5-band EQ messages that must never be
/// sent to a Px7 S2e.
pub fn is_forbidden_5band_command(cmd: BWRPCCommand) -> bool {
    (cmd.namespace, cmd.id) == (0x04, 0x29)
        || (cmd.namespace, cmd.id) == (0x04, 0x2A)
        || (cmd.namespace, cmd.id) == (0x04, 0x2B)
        || (cmd.namespace, cmd.id) == (0x04, 0x2C)
}

fn parse_on_off(s: &str) -> Option<bool> {
    match s.trim().to_lowercase().as_str() {
        "on" | "enable" | "enabled" | "true" | "1" => Some(true),
        "off" | "disable" | "disabled" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn parse_standby_minutes(val: &str) -> Option<i32> {
    let clean = val.trim().to_lowercase();
    if clean.is_empty() {
        return None;
    }
    match clean.as_str() {
        "never" | "off" | "disable" | "disabled" => Some(0),
        _ => {
            if let Some(hours_str) = clean.strip_suffix('h') {
                hours_str.trim().parse::<i32>().ok().map(|h| h.saturating_mul(60).max(0))
            } else if let Some(min_str) = clean.strip_suffix("min").or_else(|| clean.strip_suffix('m')) {
                min_str.trim().parse::<i32>().ok().map(|m| m.max(0))
            } else {
                clean.parse::<i32>().ok().map(|m| m.max(0))
            }
        }
    }
}

/// Central Windows controller, shared by the named-pipe daemon.
pub struct DeviceManager {
    pub state: Arc<RwLock<ResonateState>>,
    bw: Mutex<Option<Arc<BwSession>>>,
    bw_events: Mutex<Option<broadcast::Receiver<BWRPCMessage>>>,
    bw_profile: Mutex<BwAncWireProfile>,
    bw_class: Mutex<BwModelClass>,
    settings: Mutex<Settings>,
    verbose: AtomicBool,
    active_selector: Mutex<Option<String>>,
    auto_pause: Arc<Mutex<AutoPauseCoordinator>>,
    bw_paired: Mutex<Vec<BwPairedDevice>>,
    bw_paired_at: Mutex<Option<Instant>>,
    /// Apple model id (Bluetooth PID) of the active AirPods session, used to
    /// pick the matching BLE proximity advertisement for battery telemetry.
    apple_pid: Mutex<Option<u16>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    last_telemetry: Mutex<Option<Instant>>,
}

impl DeviceManager {
    pub fn new() -> Arc<Self> {
        let settings = Settings::load();
        let (shutdown, _) = tokio::sync::watch::channel(false);
        Arc::new(Self {
            state: Arc::new(RwLock::new(ResonateState {
                connection_state: "disconnected".to_string(),
                audio_path: "disconnected".to_string(),
                action_button: "anc".to_string(),
                noise_mode: "off".to_string(),
                mic_mode: "auto".to_string(),
                ..Default::default()
            })),
            bw: Mutex::new(None),
            bw_events: Mutex::new(None),
            bw_profile: Mutex::new(BwAncWireProfile::OriginalPx8),
            bw_class: Mutex::new(BwModelClass::OriginalPx8),
            settings: Mutex::new(settings),
            verbose: AtomicBool::new(false),
            active_selector: Mutex::new(None),
            auto_pause: Arc::new(Mutex::new(AutoPauseCoordinator::new(false))),
            bw_paired: Mutex::new(Vec::new()),
            bw_paired_at: Mutex::new(None),
            apple_pid: Mutex::new(None),
            shutdown,
            last_telemetry: Mutex::new(None),
        })
    }

    pub fn shutdown_receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    pub async fn set_verbose(&self, verbose: bool) {
        self.verbose.store(verbose, Ordering::Relaxed);
    }

    fn verbose(&self) -> bool {
        self.verbose.load(Ordering::Relaxed)
    }

    /// Auto-pause is firmware-managed on B&W; only Apple devices use the Windows coordinator.
    pub fn auto_pause_supported_for(vendor: &str) -> bool {
        vendor == "Apple"
    }

    async fn bw_session(&self) -> Result<Arc<BwSession>, String> {
        if let Some(s) = self.bw.lock().await.clone() {
            if !s.is_closed() {
                return Ok(s);
            }
        }
        self.bw.lock().await.take();
        Err("No active Bowers & Wilkins GATT session. Run 'resonate connect' first.".to_string())
    }

    async fn install_bw(&self, session: Arc<BwSession>, class: BwModelClass) {
        *self.bw_profile.lock().await = class.anc_profile();
        *self.bw_class.lock().await = class;
        *self.bw_events.lock().await = Some(session.subscribe_events());
        *self.bw.lock().await = Some(session);
        *self.bw_paired.lock().await = Vec::new();
        *self.bw_paired_at.lock().await = None;
    }

    async fn clear_bw(&self) {
        *self.bw.lock().await = None;
        *self.bw_events.lock().await = None;
        *self.bw_paired.lock().await = Vec::new();
        *self.bw_paired_at.lock().await = None;
        let mut s = self.state.write().await;
        s.bw_class.clear();
        s.bw_firmware.clear();
    }

    async fn get_profile(&self) -> BwAncWireProfile {
        *self.bw_profile.lock().await
    }

    async fn get_class(&self) -> BwModelClass {
        *self.bw_class.lock().await
    }

    /// Sends a BWRPC request on the active GATT session, refusing 5-band
    /// commands unless the connected model class supports the 5-band EQ.
    async fn bw_send<T: Serialize>(
        &self,
        command: BWRPCCommand,
        payload: Option<&T>,
        timeout: Duration,
    ) -> Result<BWRPCMessage, String> {
        let class = self.get_class().await;
        if is_forbidden_5band_command(command) && !class.allows_five_band() {
            return Err(format!(
                "Refusing to send 5-band EQ command {} [{}]: {} uses 2-band bass/treble only",
                command.name,
                command.key(),
                class.description()
            ));
        }
        let session = self.bw_session().await?;
        if self.verbose() {
            if let Ok(raw) = BWRPC::build_request(command, payload) {
                eprintln!("[B&W TX] {} [{}] {:02X?}", command.name, command.key(), raw);
            }
        }
        let result = session.send_and_wait(command, payload, timeout).await;
        match result {
            Ok(msg) => {
                if self.verbose() {
                    eprintln!(
                        "[B&W RX] {:?} {} [{}] err={} payload={:02X?}",
                        msg.kind,
                        msg.command.name,
                        msg.command.key(),
                        msg.error_code,
                        msg.payload_bytes.as_deref().unwrap_or(&[])
                    );
                }
                Ok(msg)
            }
            Err(e) => {
                if session.is_closed() {
                    self.clear_bw().await;
                }
                Err(e.to_string())
            }
        }
    }

    async fn bw_get(&self, command: BWRPCCommand) -> Result<BWRPCMessage, String> {
        self.bw_send::<()>(command, None, GET_TIMEOUT).await
    }

    /// SET + 250 ms + read-back GET (retrying read-back on device error 3 up to 3 times total).
    async fn bw_set_and_confirm<T: Serialize>(
        &self,
        set_cmd: BWRPCCommand,
        payload: &T,
        get_cmd: BWRPCCommand,
    ) -> Result<BWRPCMessage, String> {
        match self.bw_send(set_cmd, Some(payload), REPLY_TIMEOUT).await {
            Ok(set_resp) if !set_resp.succeeded() => {
                return Err(format!(
                    "Headphone rejected {} (device error {})",
                    set_cmd.name, set_resp.error_code
                ));
            }
            Ok(_) => {}
            Err(e) => {
                // BLE acks get lost: the change may have been applied anyway, so
                // let the read-back below decide instead of failing outright.
                if self.verbose() {
                    eprintln!("[B&W] {} reply lost ({e}); verifying by read-back", set_cmd.name);
                }
            }
        }
        tokio::time::sleep(READBACK_DELAY).await;
        let mut get_resp = self.bw_get(get_cmd).await?;
        let mut retries = 0;
        while get_resp.error_code == 3 && retries < 2 {
            retries += 1;
            tokio::time::sleep(READBACK_DELAY).await;
            get_resp = self.bw_get(get_cmd).await?;
        }
        if !get_resp.succeeded() {
            return Err(format!(
                "Headphone failed read-back {} (device error {})",
                get_cmd.name, get_resp.error_code
            ));
        }
        Ok(get_resp)
    }

    /// Applies one decoded BWRPC message to the shared state. Returns true if state changed.
    pub async fn apply_bw_message(&self, msg: &BWRPCMessage) -> bool {
        let mut changed = false;
        let class = self.get_class().await;
        let mut s = self.state.write().await;
        match (msg.command.namespace, msg.command.id) {
            (0x03, 0x01) if msg.succeeded() => {
                if let Some(val) = msg.decode_u8() {
                    let mut prof = *self.bw_profile.lock().await;
                    if let Some(corrected) = prof.detect_profile_correction(val) {
                        // Never flip a Px7 S2e-class device onto the Standard profile:
                        // that profile treats wire 0 as "off".
                        if !(class == BwModelClass::OriginalPx8
                            && corrected == BwAncWireProfile::Standard)
                        {
                            *self.bw_profile.lock().await = corrected;
                            prof = corrected;
                        }
                    }
                    if let Some(mode) = prof.from_wire_value(val) {
                        let canonical = mode.as_canonical_str();
                        if s.noise_mode != canonical {
                            s.noise_mode = canonical.to_string();
                            changed = true;
                        }
                    }
                }
            }
            (0x08, 0x0C) if msg.succeeded() => {
                if let Some(val) = msg.decode_i32().or_else(|| msg.decode_u8().map(i32::from))
                    && (0..=100).contains(&val)
                    && s.battery_percent != val
                {
                    s.battery_percent = val;
                    changed = true;
                }
            }
            (0x08, 0x0B) if msg.succeeded() => {
                if let Some(charging) = msg.decode_bool()
                    && s.is_charging != charging
                {
                    s.is_charging = charging;
                    changed = true;
                }
            }
            (0x0A, 0x01) if msg.succeeded() => {
                if let Some(wear) = msg.decode_bool()
                    && s.ear_detection != wear
                {
                    s.ear_detection = wear;
                    changed = true;
                }
            }
            (0x0A, 0x03) if msg.succeeded() => {
                if let Some(sens) = msg.decode_u8().filter(|v| (1..=3).contains(v))
                    && s.wear_sensitivity != sens as i32
                {
                    s.wear_sensitivity = sens as i32;
                    changed = true;
                }
            }
            (0x04, 0x18) if msg.succeeded() => {
                if let Some(val) = msg.decode_i32().filter(|v| (-60..=60).contains(v)) {
                    if s.bw_bass != Some(val) {
                        s.bw_bass = Some(val);
                        changed = true;
                    }
                    s.bw_eq_mode = "tone".to_string();
                    let preset = format_bw_tone(Some(val), s.bw_treble);
                    if s.equalizer_preset != preset {
                        s.equalizer_preset = preset;
                        changed = true;
                    }
                }
            }
            (0x04, 0x1A) if msg.succeeded() => {
                if let Some(val) = msg.decode_i32().filter(|v| (-60..=60).contains(v)) {
                    if s.bw_treble != Some(val) {
                        s.bw_treble = Some(val);
                        changed = true;
                    }
                    s.bw_eq_mode = "tone".to_string();
                    let preset = format_bw_tone(s.bw_bass, Some(val));
                    if s.equalizer_preset != preset {
                        s.equalizer_preset = preset;
                        changed = true;
                    }
                }
            }
            (0x04, 0x2A) if msg.succeeded() && class.allows_five_band() => {
                if let Some(bands) = msg
                    .deserialize_payload::<Vec<i32>>()
                    .and_then(|r| r.ok())
                    .filter(|b| b.len() >= 5 && b.iter().take(5).all(|v| (-60..=60).contains(v)))
                {
                    let bands5 = bands[..5].to_vec();
                    let preset = format!("5-band EQ: {}", format_bw_5band(&bands5));
                    if s.bw_eq_mode != "5band"
                        || s.bw_eq_bands.as_deref() != Some(bands5.as_slice())
                        || s.equalizer_preset != preset
                    {
                        s.bw_eq_mode = "5band".to_string();
                        s.bw_eq_bands = Some(bands5);
                        s.equalizer_preset = preset;
                        changed = true;
                    }
                }
            }
            (0x02, 0x06) if msg.succeeded() => {
                if let Some(minutes) = msg.decode_i32() {
                    let clamped = minutes.max(0);
                    if s.standby_minutes != clamped {
                        s.standby_minutes = clamped;
                        changed = true;
                    }
                }
            }
            (0x08, 0x2B) if msg.succeeded() => {
                if let Some(mode_val) = msg.decode_button_mode() {
                    let mapped = if mode_val == 1 { "voice" } else { "anc" };
                    if s.action_button != mapped {
                        s.action_button = mapped.to_string();
                        changed = true;
                    }
                }
            }
            _ => {}
        }
        changed
    }

    /// Polls all readable settings. Never sends 5-band EQ GET unless the
    /// connected model class is a 5-band model (Px7 S3 / Px8 S2 / S3).
    pub async fn refresh_telemetry(&self) {
        let Ok(session) = self.bw_session().await else {
            return;
        };
        let five = self.get_class().await.allows_five_band();
        let mut commands = vec![
            BWRPCatalog::ANC_GET,
            BWRPCatalog::BATTERY_PERCENTAGE_GET,
            BWRPCatalog::CHARGING_STATUS_GET,
            BWRPCatalog::WEAR_GET,
            BWRPCatalog::WEAR_SENSITIVITY_GET,
            BWRPCatalog::SLEEP_GET,
            BWRPCatalog::BUTTON_GET,
        ];
        if !five {
            // 2-band tone controls (Px7 S2/S2e, Px8, Pi series). A 5-band model
            // gets EQ_GET below instead.
            commands.push(BWRPCatalog::BASS_GET);
            commands.push(BWRPCatalog::TREBLE_GET);
        }
        for cmd in commands {
            if is_forbidden_5band_command(cmd) {
                continue;
            }
            if session.is_closed() {
                break;
            }
            match session.send_and_wait::<()>(cmd, None, GET_TIMEOUT).await {
                Ok(msg) => {
                    if self.verbose() {
                        eprintln!(
                            "[B&W telemetry] {} err={} payload={:02X?}",
                            cmd.name,
                            msg.error_code,
                            msg.payload_bytes.as_deref().unwrap_or(&[])
                        );
                    }
                    self.apply_bw_message(&msg).await;
                }
                Err(e) => {
                    if self.verbose() {
                        eprintln!("[B&W telemetry] {} failed: {e}", cmd.name);
                    }
                }
            }
        }
        if five && !session.is_closed() {
            match session
                .send_and_wait::<()>(BWRPCatalog::EQ_GET, None, GET_TIMEOUT)
                .await
            {
                Ok(msg) => {
                    if self.verbose() {
                        eprintln!(
                            "[B&W telemetry] {} err={} payload={:02X?}",
                            BWRPCatalog::EQ_GET.name,
                            msg.error_code,
                            msg.payload_bytes.as_deref().unwrap_or(&[])
                        );
                    }
                    self.apply_bw_message(&msg).await;
                }
                Err(e) => {
                    if self.verbose() {
                        eprintln!("[B&W telemetry] {} failed: {e}", BWRPCatalog::EQ_GET.name);
                    }
                }
            }
        }
    }

    /// Drains queued headphone notifications (fast path: button presses, wear
    /// sensor) and records any unsolicited change as a toast event.
    ///
    /// Kept separate from [`Self::tick`] so slow telemetry round-trips can never
    /// delay a notification.
    pub async fn drain_events(&self) -> bool {
        let mut changed = false;
        let mut ev = self.bw_events.lock().await;
        if let Some(rx) = ev.as_mut() {
            loop {
                match rx.try_recv() {
                    Ok(msg) => {
                        let before = {
                            let s = self.state.read().await;
                            (s.noise_mode.clone(), s.ear_detection)
                        };
                        if self.apply_bw_message(&msg).await {
                            changed = true;
                        }
                        let after = {
                            let s = self.state.read().await;
                            (s.noise_mode.clone(), s.ear_detection)
                        };
                        if before != after {
                            // Unsolicited change (e.g. the headphone's noise button):
                            // surface it as a transient toast in the GUI.
                            let text = if before.0 != after.0 {
                                let label = match after.0.as_str() {
                                    "anc" | "noise_cancellation" => "Noise cancellation",
                                    "transparency" | "ambient" => "Transparency",
                                    "off" => "Off",
                                    other => other,
                                };
                                format!("Listening mode: {label}")
                            } else {
                                format!("Wear detection: {}", if after.1 { "on" } else { "off" })
                            };
                            let mut s = self.state.write().await;
                            s.event_text = text;
                            s.event_seq = s.event_seq.wrapping_add(1);
                        }
                    }
                    Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }
        changed
    }

    /// Periodic tick driven by the daemon loop: refreshes telemetry and audio
    /// path, and notices a dropped GATT link. Events are drained here too, but
    /// the GUI runs [`Self::drain_events`] on a much faster loop.
    pub async fn tick(&self) {
        let mut changed = self.drain_events().await;
        // Detect a closed BLE session.
        let closed = {
            let guard = self.bw.lock().await;
            guard.as_ref().is_some_and(|s| s.is_closed())
        };
        if closed {
            self.clear_bw().await;
            let mut s = self.state.write().await;
            if s.connected && s.vendor == "Bowers & Wilkins" {
                s.connection_state = "connected (audio only)".to_string();
                changed = true;
            }
        }
        let due = {
            let last = *self.last_telemetry.lock().await;
            last.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        };
        if due && self.bw.lock().await.is_some() {
            *self.last_telemetry.lock().await = Some(Instant::now());
            self.refresh_telemetry().await;
        }
        let apple_active = {
            let s = self.state.read().await;
            s.connected && s.vendor == "Apple"
        };
        if due && apple_active && self.bw.lock().await.is_none() {
            *self.last_telemetry.lock().await = Some(Instant::now());
            self.refresh_apple_telemetry().await;
        }
        let _ = self.refresh_audio_path().await;
        if changed && self.verbose() {
            let s = self.state.read().await;
            eprintln!("[state] {}", s.to_json_compact());
        }
    }

    pub async fn refresh_audio_path(&self) -> AudioPath {
        let (name, connected) = {
            let s = self.state.read().await;
            (s.device_name.clone(), s.connected)
        };
        // Without a BLE session the device name is empty, but the wired audio path is
        // still detectable: match generic B&W endpoint/USB names instead of giving up.
        let name = if name.is_empty() {
            "Bowers & Wilkins".to_string()
        } else {
            name
        };
        let report = audio::detect_audio_path(&name, connected);
        let mut s = self.state.write().await;
        s.audio_path = report.path.as_str().to_string();
        s.audio_detail = report.detail;
        s.audio_sink = report.sink_name;
        if connected && report.path == AudioPath::UsbAudio {
            // BLE control stays up on USB-C audio: reflect it in the connection state.
            if s.vendor == "Bowers & Wilkins" && s.connection_state == "connected" {
                // keep "connected"; audio_path carries the wired detail
            }
        }
        report.path
    }

    // ------------------------------------------------------------------ connect

    async fn fetch_bw_firmware(&self) -> Option<String> {
        let session = self.bw_session().await.ok()?;
        let msg = session
            .send_and_wait::<()>(BWRPCatalog::SOFTWARE_VERSION_GET, None, GET_TIMEOUT)
            .await
            .ok()?;
        if !msg.succeeded() {
            return None;
        }
        decode_software_version(msg.payload_bytes.as_deref()?)
    }

    async fn connect_bw(&self, selector: Option<&str>) -> Response {
        let session = match BwSession::connect(selector).await {
            Ok(s) => Arc::new(s),
            Err(e) => return Response::err(0, format!("Failed to connect to Bowers & Wilkins headphone: {e}")),
        };
        let info: BwDeviceInfo = session.info.clone();

        // Resolve the model class and a friendly marketing name. B&W headphones
        // often advertise only the generic `LE_BWHP` alias, so hints are checked
        // in priority order: explicit user selection, advertised name, then
        // Windows audio endpoint / USB names. When nothing identifies the model
        // the Px7 S2e-safe class is assumed.
        let raw_name = info.name.clone();
        let generic_alias = is_bwhp_alias(&raw_name) || raw_name.is_empty();
        let mut hints: Vec<String> = Vec::new();
        if let Some(model) = selector.and_then(explicit_model_hint) {
            hints.push(model.to_string());
        }
        if !raw_name.is_empty() {
            hints.push(raw_name.clone());
        }
        hints.extend(audio::bw_endpoint_hints());
        let (class, model) = resolve_from_hints(&hints);
        let model_name = model.unwrap_or("Px7 S2e").to_string();
        let name = format!("Bowers & Wilkins {model_name}");
        if self.verbose() {
            eprintln!(
                "[B&W] model hints={:?} -> class={} ({}) model={} advertised='{}'",
                hints,
                class.as_str(),
                class.description(),
                model_name,
                raw_name
            );
        }
        let _ = generic_alias;

        self.install_bw(session, class).await;
        *self.active_selector.lock().await = Some(info.identifier.clone());
        *self.apple_pid.lock().await = None;

        {
            let mut s = self.state.write().await;
            s.connected = true;
            s.connection_state = "connected".to_string();
            s.device_name = name.clone();
            s.vendor = "Bowers & Wilkins".to_string();
            s.model_name = model_name;
            s.bw_class = class.as_str().to_string();
            s.bw_firmware.clear();
            s.audio_sink.clear();
            s.equalizer_preset.clear();
            s.bw_eq_mode.clear();
            s.bw_bass = None;
            s.bw_treble = None;
            s.bw_eq_bands = None;
            s.standby_minutes = 0;
            s.wear_sensitivity = 0;
            s.ear_detection = false;
            s.battery_percent = -1;
            s.battery_left = -1;
            s.battery_right = -1;
            s.battery_case = -1;
            s.is_charging = false;
            s.in_ear = false;
            s.in_ear_primary.clear();
            s.in_ear_secondary.clear();
        }
        {
            let mut st = self.settings.lock().await;
            // Remember that auto-connect is wanted rather than pinning a model
            // name (which could misclassify a different headphone later).
            st.last_device = Some("auto".to_string());
            let _ = st.save();
        }
        // Give the freshly subscribed notification channels a moment to settle
        // on WinRT before the first telemetry burst.
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.refresh_telemetry().await;
        // Best-effort firmware version, queried once per connection. Used for
        // diagnostics / feedback; a headphone that does not answer is fine.
        let firmware = self.fetch_bw_firmware().await.unwrap_or_default();
        {
            let mut s = self.state.write().await;
            s.bw_firmware = firmware;
        }
        self.refresh_audio_path().await;
        let path = self.state.read().await.audio_path.clone();
        Response::ok(
            0,
            format!(
                "Connected to {} over BLE GATT (audio path: {}; BLE control is independent of the audio path)",
                name, path
            ),
            Some(json!({"deviceName": name, "audioPath": path})),
        )
    }

    /// Refreshes AirPods battery/in-ear state from Apple's BLE proximity
    /// advertisement (works while connected over Classic A2DP).
    async fn refresh_apple_telemetry(&self) {
        let pid = *self.apple_pid.lock().await;
        let samples = apple_ble::scan_proximity(Duration::from_millis(1500)).await;
        let Some(prox) = apple_ble::best_for(&samples, pid) else {
            return;
        };
        let mut s = self.state.write().await;
        if !s.connected || s.vendor != "Apple" {
            return;
        }
        apply_apple_proximity(&mut s, Some(prox));
    }

    async fn connect_apple(&self, info: &BwDeviceInfo) -> Response {
        // The Classic (BR/EDR) device carries the real address for the AAP probe
        // and the Apple PID (model id). A BLE-scanned entry only has a rotating
        // BLE address, so pair it with the connected Classic device when possible.
        let classic = bt_classic::connected_apple_devices()
            .into_iter()
            .find(|d| d.address.eq_ignore_ascii_case(&info.address) || apple_names_match(&d.name, &info.name));
        let addr = classic
            .as_ref()
            .map(|d| d.address.clone())
            .filter(|a| l2cap::parse_bt_address(a).is_some())
            .unwrap_or_else(|| info.address.clone());
        let raw_name = if !info.name.is_empty() {
            info.name.clone()
        } else {
            classic.as_ref().map(|d| d.name.clone()).unwrap_or_default()
        };
        let name = apple_display_name(&raw_name);
        let pid = classic
            .as_ref()
            .and_then(|d| d.apple_pid)
            .or_else(|| bt_classic::apple_pid_for_address(&addr));

        // Grab one BLE proximity sample for the model id and battery levels.
        let samples = apple_ble::scan_proximity(Duration::from_millis(1500)).await;
        let prox = apple_ble::best_for(&samples, pid);
        let model_name = prox
            .and_then(|p| apple_ble::model_name(p.model_id))
            .map(str::to_string)
            .or_else(|| {
                if norm_name(&raw_name).contains("airpodspro3") {
                    Some("AirPods Pro 3".to_string())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| name.clone());
        let learned_pid = prox.map(|p| p.model_id).or(pid);
        *self.apple_pid.lock().await = learned_pid;

        let bt_addr = l2cap::parse_bt_address(&addr);
        let probe = match bt_addr {
            Some(a) => tokio::task::spawn_blocking(move || l2cap::probe_aap(a))
                .await
                .unwrap_or(AapProbe::Unreachable { wsa_error: -1, hint: "probe task failed".into() }),
            None => AapProbe::Unreachable {
                wsa_error: -1,
                hint: format!("no Bluetooth Classic address available for '{name}' (got '{addr}'); pair and connect the AirPods for audio first"),
            },
        };
        {
            let mut s = self.state.write().await;
            s.connected = true;
            s.device_name = name.clone();
            s.model_name = model_name;
            s.vendor = "Apple".to_string();
            s.connection_state = "connected (audio only; AAP unavailable)".to_string();
            s.bw_class.clear();
            s.bw_firmware.clear();
            s.audio_sink.clear();
            s.bw_bass = None;
            s.bw_treble = None;
            s.bw_eq_bands = None;
            s.bw_eq_mode.clear();
            s.equalizer_preset.clear();
            s.noise_mode = "off".to_string();
            apply_apple_proximity(&mut s, prox);
        }
        *self.active_selector.lock().await = Some(info.identifier.clone());
        {
            let mut st = self.settings.lock().await;
            st.last_device = Some("auto".to_string());
            let _ = st.save();
        }
        self.refresh_audio_path().await;
        match probe {
            AapProbe::Reachable => {
                self.state.write().await.connection_state = "connected (AAP probe reachable)".to_string();
                Response::ok(
                    0,
                    format!(
                        "Found '{}' and L2CAP PSM 0x1001 answered. This build does not yet run the AAP session loop over that socket; see docs/WINDOWS_PORT.md.",
                        name
                    ),
                    Some(json!({"deviceName": name, "vendor": "Apple", "aapReachable": true})),
                )
            }
            AapProbe::Unreachable { wsa_error, hint } => {
                let mut s = self.state.write().await;
                s.connection_state = "connected (audio only; AAP unavailable)".to_string();
                drop(s);
                Response::ok(
                    0,
                    format!(
                        "'{}' is connected for Bluetooth audio. The Apple Accessory Protocol channel could not be opened (Winsock error {}: {}), so ANC and listening modes are not available; battery and in-ear state come from the AirPods' BLE beacon. See docs/WINDOWS_PORT.md for the optional AAP driver route.",
                        name, wsa_error, hint
                    ),
                    Some(json!({
                        "deviceName": name,
                        "vendor": "Apple",
                        "aapReachable": false,
                        "wsaError": wsa_error,
                        "audioPath": self.state.read().await.audio_path.clone(),
                    })),
                )
            }
        }
    }

    pub async fn connect(&self, target: Option<String>) -> Response {
        // Only a target the user typed is treated as an explicit model choice
        // (e.g. `connect "Px7 S3"`). The remembered last device / "auto" never
        // pins the model class, so switching headphones still auto-detects.
        let explicit_target = target
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("auto"))
            .map(str::to_string);
        let selector = match &explicit_target {
            Some(t) => Some(t.clone()),
            None => self.settings.lock().await.last_device.clone(),
        };
        let sel_lower = selector
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("auto")
            .to_lowercase();

        // One scan pass is enough: scan_devices() already includes connected devices,
        // and each adapter call can wait up to 3 s when the Bluetooth radio is off.
        if self.verbose() {
            eprintln!("[connect] selector={:?} explicit={:?}; looking for devices…", selector, explicit_target);
        }
        let mut candidates: Vec<BwDeviceInfo> = Vec::new();
        if let Ok(scanned) = bw_gatt::scan_devices(Duration::from_millis(3500), true).await {
            candidates = scanned;
        }
        if self.verbose() {
            eprintln!("[connect] candidates={}", candidates.len());
        }

        let matches = |d: &BwDeviceInfo| -> bool {
            if sel_lower == "auto" {
                return bw_gatt::is_likely_bw(&d.name) || is_apple_model(&d.name);
            }
            // B&W families advertise as `LE_BWHP`, so accept the human model
            // names and product lines too.
            if (sel_lower.contains("px7")
                || sel_lower.contains("px8")
                || sel_lower.contains("pi5")
                || sel_lower.contains("pi6")
                || sel_lower.contains("pi7")
                || sel_lower.contains("pi8")
                || sel_lower.contains("b&w")
                || sel_lower.contains("bowers")
                || sel_lower.contains("bwhp"))
                && bw_gatt::is_likely_bw(&d.name)
                && !is_apple_model(&d.name)
            {
                return true;
            }
            d.identifier.to_lowercase().contains(&sel_lower)
                || d.name.to_lowercase().contains(&sel_lower)
                || (!d.address.is_empty() && d.address.to_lowercase() == sel_lower)
        };

        // Prefer connected candidates, then B&W over Apple.
        let mut scored: Vec<&BwDeviceInfo> = candidates.iter().filter(|d| matches(d)).collect();
        scored.sort_by_key(|d| {
            let rank = if d.connected { 0 } else { 1 };
            (rank, if is_apple_model(&d.name) { 1 } else { 0 })
        });
        if let Some(first) = scored.first() {
            if is_apple_model(&first.name) {
                return self.connect_apple(first).await;
            }
        }

        // Explicit Apple selector with no scan hit: try a connected Apple device by selector.
        if sel_lower.contains("airpods") || sel_lower.contains("beats") {
            if let Some(d) = candidates.iter().find(|d| is_apple_model(&d.name)) {
                return self.connect_apple(d).await;
            }
        }

        // Default: Bowers & Wilkins GATT session. Match by advertised name: the
        // Px7 S2e uses a rotating resolvable LE address, so the WinRT device id
        // from an earlier scan can be stale by the time the session opens.
        let bw_selector = scored
            .iter()
            .find(|d| !is_apple_model(&d.name))
            .map(|d| {
                if d.name.is_empty() {
                    d.identifier.clone()
                } else {
                    d.name.clone()
                }
            });
        // If the user explicitly named a model (e.g. "Px7 S3"), keep that
        // selector so connect_bw can use it as the model-class hint; the
        // advertised name may just be the generic `LE_BWHP` alias.
        let explicit_model = explicit_target.as_deref().and_then(explicit_model_hint);
        let effective: Option<String> = if explicit_model.is_some() {
            explicit_target.clone()
        } else {
            bw_selector.or_else(|| match selector.as_deref() {
                Some(s) if !s.eq_ignore_ascii_case("auto") => Some(s.to_string()),
                _ => None,
            })
        };
        self.connect_bw(effective.as_deref()).await
    }

    pub async fn disconnect(&self) -> Response {
        let mut session_slot = self.bw.lock().await.take();
        *self.bw_events.lock().await = None;
        *self.bw_paired.lock().await = Vec::new();
        *self.bw_paired_at.lock().await = None;
        *self.apple_pid.lock().await = None;
        if let Some(session) = session_slot.take() {
            if let Ok(s) = Arc::try_unwrap(session) {
                s.disconnect().await;
            }
        }
        {
            let mut s = self.state.write().await;
            s.connected = false;
            s.connection_state = "disconnected".to_string();
            s.bw_class.clear();
            s.bw_firmware.clear();
            s.audio_path = "disconnected".to_string();
            s.audio_detail.clear();
            s.audio_sink.clear();
            s.battery_percent = -1;
            s.battery_left = -1;
            s.battery_right = -1;
            s.battery_case = -1;
            s.is_charging = false;
            s.in_ear = false;
            s.in_ear_primary.clear();
            s.in_ear_secondary.clear();
        }
        Response::ok(0, "Disconnected active headphone session", None)
    }

    // ------------------------------------------------------------------ B&W setters

    pub async fn set_anc(&self, mode_str: &str) -> (bool, String) {
        let model = {
            let s = self.state.read().await;
            (s.connected && s.vendor == "Bowers & Wilkins", s.device_name.clone())
        };
        if !model.0 {
            return (false, "No active Bowers & Wilkins headphone connected".to_string());
        }
        let device_name = model.1;
        let Some(target_mode) = BwAncMode::parse(mode_str) else {
            return (
                false,
                format!(
                    "Unsupported Bowers & Wilkins ANC mode: '{}'. Use off, anc, or transparency.",
                    mode_str
                ),
            );
        };

        let class = self.get_class().await;
        let profile = self.get_profile().await;
        let mut wire_val = profile.to_wire_value(target_mode);
        if !anc_wire_is_allowed(class, profile, wire_val) {
            return (
                false,
                format!(
                    "Refusing to send ANC wire value {} to '{}': {} (profile {:?})",
                    wire_val, device_name, class.description(), profile
                ),
            );
        }

        let mut set_resp = match self.bw_send(BWRPCatalog::ANC_SET, Some(&wire_val), REPLY_TIMEOUT).await {
            Ok(m) => m,
            Err(e) => {
                // BLE acks get lost: the headphone often applies the change without
                // its reply reaching us in time. Verify by read-back before failing.
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Ok(m) = self.bw_get(BWRPCatalog::ANC_GET).await {
                    if m.succeeded() && m.decode_u8() == Some(wire_val) {
                        self.state.write().await.noise_mode = target_mode.as_canonical_str().to_string();
                        return (
                            true,
                            format!(
                                "ANC set to '{}' (no acknowledgement received, but the headphone's read-back confirms it)",
                                target_mode.as_canonical_str()
                            ),
                        );
                    }
                }
                return (false, format!("Failed to send B&W ANC command: {e}"));
            }
        };

        // Dynamic profile fallback on device error 6. Only allowed for hardware
        // that is not in the Px7 S2e / Px7 S2 / Px8 (original) class: flipping
        // those to the Standard profile could produce wire 0.
        if set_resp.error_code == 6 && class != BwModelClass::OriginalPx8 {
            let flipped = match profile {
                BwAncWireProfile::Standard => BwAncWireProfile::OriginalPx8,
                BwAncWireProfile::OriginalPx8 => BwAncWireProfile::Standard,
            };
            let retry_wire = flipped.to_wire_value(target_mode);
            if anc_wire_is_allowed(class, flipped, retry_wire) {
                if self.verbose() {
                    eprintln!(
                        "[B&W] ANC_SET wire={} returned error 6; switching {:?} -> {:?}",
                        wire_val, profile, flipped
                    );
                }
                *self.bw_profile.lock().await = flipped;
                wire_val = retry_wire;
                set_resp = match self.bw_send(BWRPCatalog::ANC_SET, Some(&wire_val), REPLY_TIMEOUT).await {
                    Ok(m) => m,
                    Err(e) => return (false, format!("Failed to send B&W ANC command: {e}")),
                };
            }
        }

        if !set_resp.succeeded() {
            return (
                false,
                format!(
                    "Bowers & Wilkins rejected ANC mode '{}' (device error {})",
                    target_mode.as_canonical_str(),
                    set_resp.error_code
                ),
            );
        }

        // Read-back confirmation with error-3 retry (250 ms apart, up to 3 attempts).
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut get_resp = match self.bw_get(BWRPCatalog::ANC_GET).await {
            Ok(m) => m,
            Err(e) => return (false, format!("Failed to verify B&W ANC mode after setting: {e}")),
        };
        let mut retries = 0;
        while get_resp.error_code == 3 && retries < 2 {
            retries += 1;
            tokio::time::sleep(READBACK_DELAY).await;
            get_resp = match self.bw_get(BWRPCatalog::ANC_GET).await {
                Ok(m) => m,
                Err(e) => return (false, format!("Failed to verify B&W ANC mode after setting: {e}")),
            };
        }
        if !get_resp.succeeded() {
            return (
                false,
                format!("B&W ANC read-back failed (device error {})", get_resp.error_code),
            );
        }
        let Some(val) = get_resp.decode_u8() else {
            return (false, "Bowers & Wilkins returned empty ANC read-back payload".to_string());
        };

        let mut current_prof = self.get_profile().await;
        if let Some(corrected) = current_prof.detect_profile_correction(val) {
            // Never flip a Px7 S2e-class device onto the Standard profile:
            // that profile treats wire 0 as "off".
            if !(class == BwModelClass::OriginalPx8 && corrected == BwAncWireProfile::Standard) {
                *self.bw_profile.lock().await = corrected;
                current_prof = corrected;
            }
        }
        let Some(confirmed) = current_prof.from_wire_value(val) else {
            return (
                false,
                format!("Bowers & Wilkins returned unrecognized ANC wire value {val}"),
            );
        };
        let canonical = confirmed.as_canonical_str();
        {
            let mut s = self.state.write().await;
            s.noise_mode = canonical.to_string();
        }
        if confirmed == target_mode {
            (true, format!("Bowers & Wilkins ANC mode set to {canonical}"))
        } else {
            (
                false,
                format!(
                    "Bowers & Wilkins reported ANC mode '{}' instead of '{}'",
                    canonical,
                    target_mode.as_canonical_str()
                ),
            )
        }
    }

    async fn query_tone(&self) -> (bool, String) {
        for (cmd, which) in [
            (BWRPCatalog::BASS_GET, "bass"),
            (BWRPCatalog::TREBLE_GET, "treble"),
        ] {
            match self.bw_get(cmd).await {
                Ok(m) => {
                    self.apply_bw_message(&m).await;
                }
                Err(e) => return (false, format!("Failed to query B&W {which}: {e}")),
            }
        }
        let s = self.state.read().await;
        (true, format!("Equalizer: {}", format_bw_tone(s.bw_bass, s.bw_treble)))
    }

    async fn query_five_band(&self) -> (bool, String) {
        match self.bw_get(BWRPCatalog::EQ_GET).await {
            Ok(m) => {
                if !m.succeeded() {
                    return (
                        false,
                        format!("Failed to query B&W 5-band EQ (device error {})", m.error_code),
                    );
                }
                self.apply_bw_message(&m).await;
            }
            Err(e) => return (false, format!("Failed to query B&W 5-band EQ: {e}")),
        }
        let s = self.state.read().await;
        let shown = if s.equalizer_preset.is_empty() {
            format!("5-band EQ: {}", format_bw_5band(&[0, 0, 0, 0, 0]))
        } else {
            s.equalizer_preset.clone()
        };
        (true, format!("Equalizer: {shown}"))
    }

    pub async fn set_equalizer(&self, args: &str) -> (bool, String) {
        let (connected, vendor) = {
            let s = self.state.read().await;
            (s.connected, s.vendor.clone())
        };
        let is_bw = connected && vendor == "Bowers & Wilkins";
        let class = self.get_class().await;
        if !is_bw {
            return (false, "No active Bowers & Wilkins headphone connected".to_string());
        }
        if args.trim().is_empty() {
            return if class.allows_five_band() {
                self.query_five_band().await
            } else {
                self.query_tone().await
            };
        }
        let plan = match plan_eq_args(args, class) {
            Ok(Some(p)) => p,
            Ok(None) => return (true, "No equalizer change requested.".to_string()),
            Err(e) => return (false, e),
        };
        match plan {
            EqPlan::Tone { bass, treble } => {
                if let Some(b) = bass {
                    match self
                        .bw_set_and_confirm(BWRPCatalog::BASS_SET, &b, BWRPCatalog::BASS_GET)
                        .await
                    {
                        Ok(resp) => {
                            let conf = resp.decode_i32().unwrap_or(b).clamp(-60, 60);
                            self.state.write().await.bw_bass = Some(conf);
                        }
                        Err(e) => return (false, format!("Failed to set B&W bass: {e}")),
                    }
                }
                if let Some(t) = treble {
                    match self
                        .bw_set_and_confirm(BWRPCatalog::TREBLE_SET, &t, BWRPCatalog::TREBLE_GET)
                        .await
                    {
                        Ok(resp) => {
                            let conf = resp.decode_i32().unwrap_or(t).clamp(-60, 60);
                            self.state.write().await.bw_treble = Some(conf);
                        }
                        Err(e) => return (false, format!("Failed to set B&W treble: {e}")),
                    }
                }
                {
                    let mut s = self.state.write().await;
                    s.bw_eq_mode = "tone".to_string();
                    s.equalizer_preset = format_bw_tone(s.bw_bass, s.bw_treble);
                }
                let s = self.state.read().await;
                let status_str = format_bw_tone(s.bw_bass, s.bw_treble);
                drop(s);
                (true, format!("B&W tone controls updated: {status_str}"))
            }
            EqPlan::FiveBand(bands) => {
                let resp = match self
                    .bw_set_and_confirm(BWRPCatalog::EQ_SET, &bands, BWRPCatalog::EQ_GET)
                    .await
                {
                    Ok(r) => r,
                    Err(e) => return (false, format!("Failed to set B&W 5-band EQ: {e}")),
                };
                let confirmed = resp
                    .deserialize_payload::<Vec<i32>>()
                    .and_then(|r| r.ok())
                    .filter(|v| v.len() >= 5)
                    .map(|v| v[..5].to_vec())
                    .unwrap_or(bands);
                let preset = format!("5-band EQ: {}", format_bw_5band(&confirmed));
                {
                    let mut s = self.state.write().await;
                    s.bw_eq_mode = "5band".to_string();
                    s.equalizer_preset = preset.clone();
                    s.bw_eq_bands = Some(confirmed);
                }
                (true, format!("B&W equalizer updated: {preset}"))
            }
        }
    }

    pub async fn set_ear_detection(&self, enabled: bool) -> (bool, String) {
        match self
            .bw_set_and_confirm(BWRPCatalog::WEAR_SET, &enabled, BWRPCatalog::WEAR_GET)
            .await
        {
            Ok(resp) => {
                let mut confirmed = resp.decode_bool();
                if confirmed != Some(enabled) {
                    // Firmware may be busy for ~100-250 ms right after the set.
                    tokio::time::sleep(READBACK_DELAY).await;
                    if let Ok(retry) = self.bw_get(BWRPCatalog::WEAR_GET).await
                        && retry.succeeded()
                    {
                        confirmed = retry.decode_bool();
                    }
                }
                if let Some(val) = confirmed {
                    self.state.write().await.ear_detection = val;
                }
                if confirmed == Some(enabled) {
                    (
                        true,
                        if enabled {
                            "Wear detection on — music pauses when you take the headphones off and resumes when you put them back on.".to_string()
                        } else {
                            "Wear detection off — music keeps playing when you take the headphones off.".to_string()
                        },
                    )
                } else {
                    (
                        false,
                        format!("Failed to confirm wear detection state (headphones reported {:?})", confirmed),
                    )
                }
            }
            Err(e) => (false, format!("Failed to change wear detection: {e}")),
        }
    }

    pub async fn set_wear_sensitivity(&self, level: u8) -> (bool, String) {
        if !(1..=3).contains(&level) {
            return (false, "Invalid wear sensor sensitivity (use 1..3).".to_string());
        }
        match self
            .bw_set_and_confirm(
                BWRPCatalog::WEAR_SENSITIVITY_SET,
                &level,
                BWRPCatalog::WEAR_SENSITIVITY_GET,
            )
            .await
        {
            Ok(resp) => {
                let mut confirmed = resp.decode_u8().filter(|v| (1..=3).contains(v));
                if confirmed != Some(level) {
                    tokio::time::sleep(READBACK_DELAY).await;
                    if let Ok(retry) = self.bw_get(BWRPCatalog::WEAR_SENSITIVITY_GET).await
                        && retry.succeeded()
                    {
                        confirmed = retry.decode_u8().filter(|v| (1..=3).contains(v));
                    }
                }
                if let Some(val) = confirmed {
                    self.state.write().await.wear_sensitivity = val as i32;
                }
                let label = match level {
                    1 => "Low",
                    2 => "Normal",
                    _ => "High",
                };
                if confirmed == Some(level) {
                    (
                        true,
                        format!("Wear detection sensitivity set to {label} (confirmed by headphones)"),
                    )
                } else {
                    (
                        false,
                        format!("Failed to confirm wear detection sensitivity (headphones reported {:?})", confirmed),
                    )
                }
            }
            Err(e) => (false, format!("Failed to set wear detection sensitivity: {e}")),
        }
    }

    pub async fn set_wear_sensor_string(&self, action: &str) -> (bool, String) {
        let clean = action.trim().to_lowercase();
        match clean.as_str() {
            "on" | "enable" | "true" | "1" => self.set_ear_detection(true).await,
            "off" | "disable" | "false" | "0" => self.set_ear_detection(false).await,
            "low" | "medium" | "normal" | "high" => {
                let Some(level) = parse_bw_wear_sensitivity(&clean) else {
                    return (false, "Invalid wear sensor sensitivity.".to_string());
                };
                self.set_wear_sensitivity(level).await
            }
            other => (
                false,
                format!("Unknown wear sensor action '{other}'. Use on, off, low, normal/medium, or high."),
            ),
        }
    }

    pub async fn set_standby(&self, val: &str) -> (bool, String) {
        let Some(minutes) = parse_standby_minutes(val) else {
            return (
                false,
                format!("Invalid standby value '{val}'. Use minutes (e.g. 30), '30m', '1h', or 'never'."),
            );
        };
        match self
            .bw_set_and_confirm(BWRPCatalog::SLEEP_SET, &minutes, BWRPCatalog::SLEEP_GET)
            .await
        {
            Ok(resp) => {
                let confirmed = resp.decode_i32().unwrap_or(minutes).max(0);
                self.state.write().await.standby_minutes = confirmed;
                let shown = if confirmed == 0 {
                    "never".to_string()
                } else {
                    format!("{confirmed} min")
                };
                (true, format!("Standby timer set to {shown}"))
            }
            Err(e) => (false, format!("Failed to set standby timer: {e}")),
        }
    }

    pub async fn set_action_button(&self, action: &str) -> (bool, String) {
        let Some((mode, _canonical)) = parse_bw_action_button(action) else {
            return (
                false,
                format!("Invalid action button mode '{action}'. Use 'anc' or 'voice'."),
            );
        };
        match self
            .bw_set_and_confirm(BWRPCatalog::BUTTON_SET, &mode, BWRPCatalog::BUTTON_GET)
            .await
        {
            Ok(resp) => {
                let confirmed_mode = resp.decode_button_mode().unwrap_or(mode);
                let chosen = if confirmed_mode == 1 { "voice" } else { "anc" };
                self.state.write().await.action_button = chosen.to_string();
                (true, format!("Action button configured to {chosen}"))
            }
            Err(e) => (false, format!("Failed to configure action button: {e}")),
        }
    }

    // ------------------------------------------------------------------ multipoint

    async fn refresh_bw_multipoint(&self, force: bool) -> Result<Vec<BwPairedDevice>, String> {
        if !force {
            let cached = self.bw_paired.lock().await.clone();
            let recent = self
                .bw_paired_at
                .lock()
                .await
                .is_some_and(|t| t.elapsed() < Duration::from_secs(15));
            if !cached.is_empty() && recent {
                return Ok(cached);
            }
        }
        let count_msg = self
            .bw_send(BWRPCatalog::PAIRED_DEVICE_COUNT_GET, None::<&()>, REPLY_TIMEOUT)
            .await?;
        if !count_msg.succeeded() {
            return Err(format!(
                "Paired device count query rejected (device error {})",
                count_msg.error_code
            ));
        }
        let count = parse_bw_paired_count(&count_msg).unwrap_or(0).min(16);
        let mut fresh = Vec::with_capacity(count);
        for i in 0..count {
            let idx = i as u8;
            match self
                .bw_send(BWRPCatalog::PAIRED_DEVICE_GET, Some(&idx), GET_TIMEOUT)
                .await
            {
                Ok(msg) if msg.succeeded() => {
                    if let Some(ref payload) = msg.payload_bytes
                        && let Some(dev) = decode_paired_device(i, payload)
                    {
                        fresh.push(dev);
                    }
                }
                _ => {}
            }
        }
        fresh.sort_by_key(|d| d.id);
        *self.bw_paired.lock().await = fresh.clone();
        *self.bw_paired_at.lock().await = Some(Instant::now());
        Ok(fresh)
    }

    async fn multipoint_target(&self, action: &str, target: &str) -> Result<(bool, String), String> {
        let Some(target_trim) = (!target.trim().is_empty()).then(|| target.trim()) else {
            return Err("Target device (index, name, or MAC address) must be specified.".to_string());
        };
        if self.bw_paired.lock().await.is_empty() {
            let _ = self.refresh_bw_multipoint(true).await;
        }
        let devices = self.bw_paired.lock().await.clone();
        let matched = devices.iter().find(|d| {
            d.id.to_string() == target_trim
                || d.address.eq_ignore_ascii_case(target_trim)
                || d.name.to_lowercase().contains(&target_trim.to_lowercase())
        });
        let Some(dev) = matched.cloned() else {
            return Err(format!(
                "Device '{target_trim}' not found in paired multipoint list. Run 'resonate multipoint' to view devices."
            ));
        };
        let idx = dev.id as u8;
        let (cmd, verb) = match action {
            "connect" => (BWRPCatalog::PAIRED_DEVICE_CONNECT, "connect"),
            "remove" => (BWRPCatalog::PAIRED_DEVICE_REMOVE, "remove"),
            _ => (BWRPCatalog::PAIRED_DEVICE_DISCONNECT, "disconnect"),
        };
        match self.bw_send(cmd, Some(&idx), Duration::from_millis(2000)).await {
            Ok(resp) if resp.succeeded() => {
                *self.bw_paired_at.lock().await = None;
                // Give the headphone a moment, then poll until the list reflects the
                // request: phones often reconnect immediately, which used to look
                // like the button did nothing.
                let mut final_connected = None;
                let mut final_listed = true;
                for _ in 0..5 {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    let Ok(list) = self.refresh_bw_multipoint(true).await else {
                        continue;
                    };
                    let entry = list.iter().find(|d| d.id == dev.id);
                    final_connected = entry.map(|d| d.connected);
                    final_listed = entry.is_some();
                    let done = match action {
                        "connect" => final_connected == Some(true),
                        "remove" => !final_listed,
                        _ => final_connected == Some(false),
                    };
                    if done {
                        break;
                    }
                }
                let msg = match (action, final_connected, final_listed) {
                    ("disconnect", Some(true), _) => format!(
                        "Requested disconnect for {}, but it reconnected immediately - turn off Bluetooth on that device to keep it disconnected",
                        dev.name
                    ),
                    ("disconnect", _, _) => format!("Disconnected multipoint device [{}]: {} ({})", dev.id, dev.name, dev.address),
                    ("connect", Some(true), _) => format!("Connected multipoint device [{}]: {} ({})", dev.id, dev.name, dev.address),
                    ("connect", _, _) => format!("Requested connect for {}, but the headphone does not report it connected yet", dev.name),
                    ("remove", _, _) => format!("Removed pairing for [{}]: {} ({})", dev.id, dev.name, dev.address),
                    _ => format!("{verb} requested for {} ({})", dev.name, dev.address),
                };
                Ok((true, msg))
            }
            Ok(resp) => Err(format!(
                "Headphone rejected multipoint {verb} for {} (device error {})",
                dev.name, resp.error_code
            )),
            Err(e) => Err(format!("Failed to send multipoint {verb} for {}: {e}", dev.name)),
        }
    }

    // ------------------------------------------------------------------ dispatch

    /// Handles one IPC request from the CLI.
    pub async fn dispatch(&self, req: Request) -> Response {
        let args = &req.args;
        let arg0 = args.first().map(String::as_str).unwrap_or("");
        match req.command.as_str() {
            "ping" => Response::ok(0, "pong", None),
            "verbose" => {
                self.set_verbose(parse_on_off(arg0).unwrap_or(true)).await;
                Response::ok(0, format!("verbose={}", self.verbose()), None)
            }
            "status" => {
                let s = self.state.read().await;
                let data: Value = serde_json::from_str(&s.to_json_pretty()).unwrap_or(Value::Null);
                Response::ok(0, "Status refreshed.", Some(data))
            }
            "battery" => {
                let s = self.state.read().await;
                if !s.connected {
                    return Response::err(0, "No active headphone session connected");
                }
                let pct = if s.battery_percent >= 0 {
                    format!("{}%", s.battery_percent)
                } else {
                    "unknown".to_string()
                };
                let msg = format!(
                    "{}: {} ({})",
                    s.device_name,
                    pct,
                    if s.is_charging { "charging" } else { "not charging" }
                );
                Response::ok(
                    0,
                    msg,
                    Some(json!({"batteryPercent": s.battery_percent, "isCharging": s.is_charging})),
                )
            }
            "devices" => {
                if self.verbose() {
                    eprintln!("[devices] listing connected BLE devices…");
                }
                let mut list: Vec<BwDeviceInfo> = bw_gatt::connected_devices().await;
                if self.verbose() {
                    eprintln!("[devices] connected={}; scanning…", list.len());
                }
                if let Ok(scanned) = bw_gatt::scan_devices(Duration::from_millis(2500), false).await {
                    if self.verbose() {
                        eprintln!("[devices] scan returned {}", scanned.len());
                    }
                    for d in scanned {
                        if let Some(existing) = list.iter_mut().find(|c| c.identifier == d.identifier) {
                            if existing.rssi.is_none() {
                                existing.rssi = d.rssi;
                            }
                        } else {
                            list.push(d);
                        }
                    }
                }
                if self.verbose() {
                    eprintln!("[devices] done, {} device(s)", list.len());
                }
                let mut lines = Vec::new();
                for d in &list {
                    lines.push(format!(
                        "{}  [{}]{}",
                        friendly_device_name(d.display_name()),
                        if d.address.is_empty() { &d.identifier } else { &d.address },
                        if d.connected { "  (connected)" } else { "" }
                    ));
                }
                if lines.is_empty() {
                    lines.push("No Bowers & Wilkins or AirPods devices found. Pair the headphone in Windows Settings and wake it.".to_string());
                }
                Response::ok(0, lines.join("\n"), Some(json!(list)))
            }
            "connect" => self.connect(args.first().cloned()).await,
            "disconnect" => self.disconnect().await,
            "anc" => {
                let (connected, vendor) = {
                    let s = self.state.read().await;
                    (s.connected, s.vendor.clone())
                };
                if !connected {
                    return Response::err(0, "No active headphone session connected");
                }
                if vendor != "Bowers & Wilkins" {
                    return Response::err(
                        0,
                        "Apple listening modes require the AAP control channel, which is unavailable for this AirPods session (audio-only).",
                    );
                }
                let current = self.state.read().await.noise_mode.clone();
                let target: Option<String> = match arg0.to_lowercase().as_str() {
                    "" | "get" | "status" => None,
                    "toggle" => Some(match current.as_str() {
                        "anc" => "transparency".to_string(),
                        "transparency" => "off".to_string(),
                        _ => "anc".to_string(),
                    }),
                    _ => Some(arg0.to_string()),
                };
                let Some(target_mode) = target else {
                    return Response::ok(
                        0,
                        format!("ANC mode: {current}"),
                        Some(json!({"noiseMode": current})),
                    );
                };
                let (ok, msg) = self.set_anc(&target_mode).await;
                let mode = self.state.read().await.noise_mode.clone();
                if ok {
                    Response::ok(0, msg, Some(json!({"noiseMode": mode})))
                } else {
                    Response::err(0, msg)
                }
            }
            "eq" => {
                let joined = args.join(" ");
                let (ok, msg) = self.set_equalizer(&joined).await;
                let s = self.state.read().await;
                let data = json!({
                    "bwEqMode": s.bw_eq_mode,
                    "bwBass": s.bw_bass,
                    "bwTreble": s.bw_treble,
                    "equalizerPreset": s.equalizer_preset,
                });
                drop(s);
                if ok { Response::ok(0, msg, Some(data)) } else { Response::err(0, msg) }
            }
            "wear-sensor" => {
                let (connected, vendor) = {
                    let s = self.state.read().await;
                    (s.connected, s.vendor.clone())
                };
                if !connected {
                    return Response::err(0, "No active headphone session connected");
                }
                if vendor == "Apple" {
                    return Response::err(0, "Apple ear detection requires the AAP control channel, unavailable for this audio-only AirPods session.");
                }
                if arg0.is_empty() || arg0.eq_ignore_ascii_case("get") {
                    self.refresh_telemetry().await;
                    let s = self.state.read().await;
                    let sens = match s.wear_sensitivity {
                        1 => "Low",
                        2 => "Normal",
                        3 => "High",
                        _ => "unknown",
                    };
                    return Response::ok(
                        0,
                        format!(
                            "Wear detection: {}; sensitivity: {} ({} )",
                            if s.ear_detection { "on" } else { "off" },
                            sens,
                            if s.ear_detection {
                                "music pauses when you take the headphones off"
                            } else {
                                "music keeps playing when you take them off"
                            }
                        ),
                        Some(json!({"earDetection": s.ear_detection, "wearSensitivity": s.wear_sensitivity})),
                    );
                }
                let (ok, msg) = self.set_wear_sensor_string(arg0).await;
                if ok { Response::ok(0, msg, None) } else { Response::err(0, msg) }
            }
            "auto-pause" => {
                let (connected, vendor) = {
                    let s = self.state.read().await;
                    (s.connected, s.vendor.clone())
                };
                if !connected {
                    return Response::err(0, "No active headphone session connected");
                }
                if arg0.is_empty() || arg0.eq_ignore_ascii_case("get") {
                    let s = self.state.read().await;
                    return Response::ok(
                        0,
                        format!("Auto-pause: {}", if s.auto_pause { "on" } else { "off" }),
                        Some(json!({"autoPause": s.auto_pause})),
                    );
                }
                let Some(enabled) = parse_on_off(arg0) else {
                    return Response::err(0, format!("Unknown auto-pause action '{arg0}'. Use on or off."));
                };
                {
                    let mut st = self.settings.lock().await;
                    st.auto_pause = enabled;
                    let _ = st.save();
                }
                if Self::auto_pause_supported_for(&vendor) {
                    self.auto_pause.lock().await.set_enabled(enabled);
                    self.state.write().await.auto_pause = enabled;
                    Response::ok(
                        0,
                        format!("Auto-pause {}", if enabled { "enabled" } else { "disabled" }),
                        Some(json!({"autoPause": enabled})),
                    )
                } else {
                    // B&W firmware pauses/resumes on its own wear sensor. Running the
                    // Windows coordinator as well would double-fire (pause then resume).
                    self.auto_pause.lock().await.set_enabled(false);
                    self.state.write().await.auto_pause = false;
                    Response::ok(
                        0,
                        format!(
                            "Auto-pause is handled by the {} firmware's wear sensor. The Windows coordinator stays disabled to avoid double-pausing.",
                            vendor
                        ),
                        Some(json!({"autoPause": false, "firmwareManaged": true, "requested": enabled})),
                    )
                }
            }
            "conv-aware" => self.apple_only_toggle(arg0, "Conversation Awareness").await,
            "one-bud-anc" => self.apple_only_toggle(arg0, "One-bud ANC").await,
            "mic" | "chime" => Response::err(
                0,
                format!(
                    "'{}' requires the Apple Accessory Protocol channel, which is not available for this AirPods session (see docs/WINDOWS_PORT.md).",
                    req.command
                ),
            ),
            "standby" => {
                let (connected, vendor) = {
                    let s = self.state.read().await;
                    (s.connected, s.vendor.clone())
                };
                if !connected || vendor != "Bowers & Wilkins" {
                    return Response::err(0, "No active Bowers & Wilkins headphone connected");
                }
                if arg0.is_empty() {
                    let minutes = self.state.read().await.standby_minutes;
                    let shown = if minutes == 0 { "never".to_string() } else { format!("{minutes} min") };
                    return Response::ok(0, format!("Standby timer: {shown}"), Some(json!({"standbyMinutes": minutes})));
                }
                let (ok, msg) = self.set_standby(arg0).await;
                let minutes = self.state.read().await.standby_minutes;
                if ok {
                    Response::ok(0, msg, Some(json!({"standbyMinutes": minutes})))
                } else {
                    Response::err(0, msg)
                }
            }
            "button" => {
                let (connected, vendor) = {
                    let s = self.state.read().await;
                    (s.connected, s.vendor.clone())
                };
                if !connected || vendor != "Bowers & Wilkins" {
                    return Response::err(0, "Action button only supported on Bowers & Wilkins headphones");
                }
                if arg0.is_empty() {
                    let btn = self.state.read().await.action_button.clone();
                    return Response::ok(0, format!("Action button: {btn}"), Some(json!({"actionButton": btn})));
                }
                let (ok, msg) = self.set_action_button(arg0).await;
                let btn = self.state.read().await.action_button.clone();
                if ok {
                    Response::ok(0, msg, Some(json!({"actionButton": btn})))
                } else {
                    Response::err(0, msg)
                }
            }
            "rename" => {
                let joined = args.join(" ");
                let (connected, vendor, current) = {
                    let s = self.state.read().await;
                    (s.connected, s.vendor.clone(), s.device_name.clone())
                };
                if !connected {
                    return Response::err(0, "No active headphone session connected");
                }
                if joined.trim().is_empty() {
                    return Response::ok(0, current, None);
                }
                match crate::protocols::aap::validate_device_name(&joined) {
                    Ok(trimmed) => {
                        let mut st = self.settings.lock().await;
                        let active_sel = self.active_selector.lock().await.clone();
                        if let Some(sel) = active_sel {
                            st.device_aliases.insert(sel, trimmed.to_string());
                        }
                        st.device_aliases.insert(current.clone(), trimmed.to_string());
                        let _ = st.save();
                        drop(st);
                        self.state.write().await.device_name = trimmed.to_string();
                        let note = if vendor == "Bowers & Wilkins" {
                            " (local alias only; Px7 S2e firmware has no rename RPC)"
                        } else {
                            " (local alias only; AAP rename is unavailable without the AAP channel)"
                        };
                        Response::ok(0, format!("Renamed device to '{trimmed}'{note}"), None)
                    }
                    Err(e) => Response::err(0, e),
                }
            }
            "multipoint" => {
                let (connected, vendor) = {
                    let s = self.state.read().await;
                    (s.connected, s.vendor.clone())
                };
                if !connected || vendor != "Bowers & Wilkins" {
                    return Response::err(0, "No active Bowers & Wilkins headphone supporting multipoint");
                }
                let action_owned = if arg0.is_empty() || arg0.eq_ignore_ascii_case("list") {
                    "list".to_string()
                } else {
                    arg0.to_lowercase()
                };
                let action = action_owned.as_str();
                match action {
                    "list" => match self.refresh_bw_multipoint(false).await {
                        Ok(list) => {
                            let lines: Vec<String> = list
                                .iter()
                                .map(|d| {
                                    format!(
                                        "[{}] {} ({}){}",
                                        d.id,
                                        d.name,
                                        d.address,
                                        if d.connected { " - connected" } else { "" }
                                    )
                                })
                                .collect();
                            let msg = if lines.is_empty() {
                                "No paired multipoint devices reported".to_string()
                            } else {
                                lines.join("\n")
                            };
                            Response::ok(0, msg, Some(json!(list)))
                        }
                        Err(e) => Response::err(0, e),
                    },
                    "connect" | "disconnect" | "remove" => {
                        let target = args.get(1).cloned().unwrap_or_default();
                        match self.multipoint_target(action, &target).await {
                            Ok((true, msg)) => Response::ok(0, msg, Some(json!(self.bw_paired.lock().await.clone()))),
                            Ok((false, msg)) => Response::err(0, msg),
                            Err(e) => Response::err(0, e),
                        }
                    }
                    other => Response::err(
                        0,
                        format!("Unknown multipoint action '{other}'. Use list, connect <target>, disconnect <target>, or remove <target>."),
                    ),
                }
            }
            "shutdown" => {
                self.request_shutdown();
                Response::ok(0, "Daemon shutting down", None)
            }
            other => Response::err(0, format!("Unknown command '{other}'")),
        }
    }

    async fn apple_only_toggle(&self, _arg0: &str, label: &str) -> Response {
        let (connected, vendor) = {
            let s = self.state.read().await;
            (s.connected, s.vendor.clone())
        };
        if !connected || vendor != "Apple" {
            return Response::err(0, format!("{label} is only supported on Apple AirPods"));
        }
        Response::err(
            0,
            format!("{label} requires the Apple Accessory Protocol channel, which is not available for this AirPods session (see docs/WINDOWS_PORT.md)."),
        )
    }
}

#[allow(dead_code)]
fn _referenced(cmd: BWRPCCommand) -> bool {
    is_forbidden_5band_command(cmd)
}

#[allow(dead_code)]
fn _unused_format() -> String {
    format_bw_5band(&[0, 0, 0, 0, 0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bw_models::plan_tone_args;

    #[test]
    fn px7_s2e_detection() {
        assert!(is_px7_s2e_model("Px7 S2e"));
        assert!(is_px7_s2e_model("B&W Px7 S2e"));
        assert!(is_px7_s2e_model("PX7S2E"));
        assert!(is_px7_s2e_model("Px7 S2"));
        assert!(!is_px7_s2e_model("Px7 S3"));
        assert!(!is_px7_s2e_model("AirPods Pro 3"));
    }

    #[test]
    fn px7_s2e_anc_never_uses_wire_zero() {
        let (class, model) = resolve_from_hints(&["Px7 S2e".to_string()]);
        assert_eq!(class, BwModelClass::OriginalPx8);
        assert_eq!(model, Some("Px7 S2e"));
        let profile = class.anc_profile();
        assert_eq!(profile, BwAncWireProfile::OriginalPx8);
        assert_eq!(profile.to_wire_value(BwAncMode::Off), 1);
        assert_eq!(profile.to_wire_value(BwAncMode::NoiseCancellation), 2);
        assert_eq!(profile.to_wire_value(BwAncMode::PassThrough), 3);
        for mode in [BwAncMode::Off, BwAncMode::NoiseCancellation, BwAncMode::PassThrough] {
            let wire = profile.to_wire_value(mode);
            assert!(wire != 0);
            assert!(anc_wire_is_allowed(class, profile, wire));
        }
        // Even if a Standard profile were somehow selected, wire 0 is refused for Px7 S2e.
        assert!(!anc_wire_is_allowed(BwModelClass::OriginalPx8, BwAncWireProfile::Standard, 0));
        assert!(!anc_wire_is_allowed(BwModelClass::OriginalPx8, BwAncWireProfile::OriginalPx8, 0));
        // Px7 S2 and original Px8 share the class (wire 0 refused).
        for name in ["B&W Px7 S2", "Bowers & Wilkins Px8", "LE_BWHP"] {
            let (c, _) = resolve_from_hints(&[name.to_string()]);
            assert_eq!(c, BwModelClass::OriginalPx8, "{name}");
            assert!(!anc_wire_is_allowed(c, BwAncWireProfile::Standard, 0), "{name}");
        }
        // Px7 S3 / Px8 S2 use the Standard profile where wire 0 is valid.
        let (s3, m3) = resolve_from_hints(&["Bowers & Wilkins Px7 S3".to_string()]);
        assert_eq!((s3, m3), (BwModelClass::FiveBand, Some("Px7 S3")));
        assert!(anc_wire_is_allowed(s3, BwAncWireProfile::Standard, 0));
        // Pi in-ears allow wire 0 under Standard as well, but never under OriginalPx8.
        let (pi, _) = resolve_from_hints(&["Bowers & Wilkins Pi8".to_string()]);
        assert_eq!(pi, BwModelClass::InEar);
        assert!(anc_wire_is_allowed(pi, BwAncWireProfile::Standard, 0));
        assert!(!anc_wire_is_allowed(pi, BwAncWireProfile::OriginalPx8, 0));
    }

    #[test]
    fn five_band_commands_are_forbidden() {
        for cmd in [
            BWRPCatalog::EQ_SET,
            BWRPCatalog::EQ_GET,
            BWRPCatalog::EQ_BYPASS_SET,
            BWRPCatalog::EQ_BYPASS_GET,
        ] {
            assert!(is_forbidden_5band_command(cmd), "{} should be forbidden", cmd.name);
        }
        for cmd in [
            BWRPCatalog::ANC_SET,
            BWRPCatalog::ANC_GET,
            BWRPCatalog::BASS_SET,
            BWRPCatalog::BASS_GET,
            BWRPCatalog::TREBLE_SET,
            BWRPCatalog::TREBLE_GET,
            BWRPCatalog::WEAR_SET,
            BWRPCatalog::SLEEP_SET,
            BWRPCatalog::BUTTON_SET,
        ] {
            assert!(!is_forbidden_5band_command(cmd), "{} should be allowed", cmd.name);
        }
    }

    #[test]
    fn tone_plan_basics() {
        assert_eq!(plan_tone_args("").unwrap(), (None, None));
        assert_eq!(plan_tone_args("flat").unwrap(), (Some(0), Some(0)));
        assert_eq!(plan_tone_args("bass 2 treble -1").unwrap(), (Some(20), Some(-10)));
        assert_eq!(plan_tone_args("2, -1.5").unwrap(), (Some(20), Some(-15)));
        assert_eq!(plan_tone_args("0").unwrap(), (Some(0), Some(0)));
        assert_eq!(plan_tone_args("0.5").unwrap(), (Some(5), None));
        assert!(plan_tone_args("0 1 2 1 0").is_err());
        assert!(plan_tone_args("0 1 2 1").is_err());
        assert!(plan_tone_args("1 2 3").is_err());
        assert_eq!(plan_tone_args("bass 9").unwrap().0, Some(9));
        assert_eq!(plan_tone_args("bass 6").unwrap().0, Some(60));
        assert!(plan_tone_args("bass loud").is_err());
    }

    #[test]
    fn standby_parsing() {
        assert_eq!(parse_standby_minutes("never"), Some(0));
        assert_eq!(parse_standby_minutes("30"), Some(30));
        assert_eq!(parse_standby_minutes("30m"), Some(30));
        assert_eq!(parse_standby_minutes("2h"), Some(120));
        assert_eq!(parse_standby_minutes("15min"), Some(15));
        assert_eq!(parse_standby_minutes("abc"), None);
    }

    #[test]
    fn auto_pause_only_for_apple() {
        assert!(DeviceManager::auto_pause_supported_for("Apple"));
        assert!(!DeviceManager::auto_pause_supported_for("Bowers & Wilkins"));
    }
}
