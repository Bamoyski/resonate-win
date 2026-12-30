//! Bowers & Wilkins BLE GATT transport for Windows (WinRT via `bluest`).
//!
//! Replacement for upstream `transport::bluez` (BlueZ D-Bus). The RPC protocol
//! codec lives untouched in [`crate::protocols::bw`]; this module only moves bytes
//! and demultiplexes responses / notifications.
//!
//! The BLE control channel is independent of the audio path: it stays usable while
//! audio plays over USB-C (wired) or Bluetooth A2DP, and is only unavailable when
//! the headphone radio is off (passive 3.5 mm analog).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bluest::{
    Adapter, Characteristic, CharacteristicProperties, Device, Uuid,
};
use futures::StreamExt;
use serde::Serialize;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};

use crate::protocols::bw::{
    BWRPC, BWRPCCommand, BWRPCMessage, BWRPCMessageKind, BWRPCatalog, BW_NOTIFICATION_UUID,
    BW_REQUEST_UUID, BW_RESPONSE_UUID,
};

/// Summary of a BLE device found by scanning or already connected to the adapter.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BwDeviceInfo {
    pub identifier: String,
    pub name: String,
    pub address: String,
    pub connected: bool,
    pub rssi: Option<i16>,
}

impl BwDeviceInfo {
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.identifier
        } else {
            &self.name
        }
    }
}

/// Maximum time to wait for a write to the request characteristic.
const WRITE_TIMEOUT: Duration = Duration::from_secs(4);
/// Default wait for a matching RPC response.
const DEFAULT_REPLY_TIMEOUT: Duration = Duration::from_millis(1800);

type PendingKey = (u8, u8);

/// Errors surfaced by the BLE transport.
#[derive(Debug, thiserror::Error)]
pub enum BwTransportError {
    #[error("Bluetooth adapter unavailable: {0}")]
    Adapter(String),
    #[error("No matching Bowers & Wilkins headphone found: {0}")]
    NotFound(String),
    #[error("Bluetooth connection failed: {0}")]
    Connect(String),
    #[error("GATT discovery failed: {0}")]
    Gatt(String),
    #[error("B&W RPC characteristic missing: {0}")]
    MissingCharacteristic(String),
    #[error("BLE write failed: {0}")]
    Write(String),
    #[error("Timed out waiting for B&W RPC response to {0}")]
    ReplyTimeout(String),
    #[error("RPC encode error: {0}")]
    Encode(#[from] crate::protocols::bw::BWRPCError),
}

pub fn is_likely_bw(name: &str) -> bool {
    let norm: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    norm.contains("bowerswilkins")
        || norm.contains("bwhp")
        || ["px7", "px8", "pi5", "pi6", "pi7", "pi8"]
            .iter()
            .any(|p| norm.contains(p))
}

async fn default_adapter() -> Result<Adapter, BwTransportError> {
    let adapter = Adapter::default()
        .await
        .ok_or_else(|| BwTransportError::Adapter("no Bluetooth adapter available on this system".to_string()))?;
    // Never wait forever: with Bluetooth turned off (or no antenna) the WinRT radio
    // stays unavailable indefinitely, and a hung scan blocks every CLI command.
    tokio::time::timeout(Duration::from_secs(3), adapter.wait_available())
        .await
        .map_err(|_| {
            BwTransportError::Adapter(
                "Bluetooth radio unavailable (Bluetooth is turned off or missing)".to_string(),
            )
        })?
        .map_err(|e| BwTransportError::Adapter(e.to_string()))?;
    Ok(adapter)
}

async fn summarize(device: &Device, rssi: Option<i16>, adv_name: Option<&str>) -> BwDeviceInfo {
    let name = device
        .name_async()
        .await
        .ok()
        .or_else(|| adv_name.map(ToString::to_string))
        .unwrap_or_default();
    let identifier = device.id().to_string();
    let address = extract_address(&identifier, &name);
    BwDeviceInfo {
        identifier,
        name,
        address,
        connected: device.is_connected().await,
        rssi,
    }
}

/// WinRT device ids look like `BluetoothLE#BluetoothLE<adapter>:<device>`; return the
/// trailing device address when present, otherwise an empty string.
fn extract_address(identifier: &str, _name: &str) -> String {
    identifier
        .rsplit(':')
        .next()
        .filter(|s| s.len() == 17 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-'))
        .map(|s| s.replace('-', ":").to_uppercase())
        .unwrap_or_default()
}

fn matches_selector(info: &BwDeviceInfo, selector: &str) -> bool {
    let sel = selector.trim().to_ascii_lowercase();
    if sel.is_empty() || sel == "auto" {
        return is_likely_bw(&info.name);
    }
    if (sel.contains("px7") || sel.contains("px8") || sel.contains("pi5") || sel.contains("pi6") || sel.contains("pi7") || sel.contains("pi8") || sel.contains("bowers") || sel.contains("b&w") || sel.contains("bwhp"))
        && is_likely_bw(&info.name)
    {
        return true;
    }
    info.identifier.to_ascii_lowercase().contains(&sel)
        || info.name.to_ascii_lowercase().contains(&sel)
        || (!info.address.is_empty() && info.address.to_ascii_lowercase() == sel)
}

/// Lists Bowers & Wilkins devices currently connected to the Bluetooth adapter.
pub async fn connected_devices() -> Vec<BwDeviceInfo> {
    let Ok(adapter) = default_adapter().await else {
        return Vec::new();
    };
    let Ok(devices) = adapter.connected_devices().await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for device in devices {
        let info = summarize(&device, None, None).await;
        if is_likely_bw(&info.name) || info.name.to_ascii_lowercase().contains("airpods") || info.name.to_ascii_lowercase().contains("beats") {
            out.push(info);
        }
    }
    out
}

/// Scans BLE advertisers for a window and returns Bowers & Wilkins devices (plus any
/// connected ones). Useful for `resonate devices` and for discovery when the headphone
/// is not yet connected to Windows.
///
/// With `stop_on_bw_match` the scan returns as soon as a B&W advertiser is seen: the
/// connect path does not need to wait out the whole window once the headphone is there.
pub async fn scan_devices(timeout: Duration, stop_on_bw_match: bool) -> Result<Vec<BwDeviceInfo>, BwTransportError> {
    let adapter = default_adapter().await?;
    let mut found: HashMap<String, BwDeviceInfo> = HashMap::new();

    // AirPods pair and stream over Classic Bluetooth and stop advertising a
    // named BLE beacon once connected, so the BLE scan alone never finds them.
    // Enumerate connected Classic Apple devices (name + BR/EDR address) first:
    // the address is the one the AAP probe needs, and its PID identifies the
    // model. They rank as connected in the results.
    for d in super::bt_classic::connected_apple_devices() {
        let identifier = format!("BTHENUM\\DEV_{}", d.address.replace(':', ""));
        found.insert(
            identifier.clone(),
            BwDeviceInfo { identifier, name: d.name, address: d.address, connected: true, rssi: None },
        );
    }

    if let Ok(devices) = adapter.connected_devices().await {
        for d in devices {
            let info = summarize(&d, None, None).await;
            found.insert(info.identifier.clone(), info);
        }
        if stop_on_bw_match && found.values().any(|d| is_likely_bw(&d.name)) {
            return Ok(found.into_values().collect());
        }
    }

    if let Ok(mut ads) = adapter.scan(&[]).await {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, ads.next()).await {
                Ok(Some(adv)) => {
                    let adv_name = adv.adv_data.local_name.clone();
                    let info = summarize(&adv.device, adv.rssi, adv_name.as_deref()).await;
                    let matched = stop_on_bw_match && is_likely_bw(&info.name);
                    found.insert(info.identifier.clone(), info);
                    if matched {
                        break;
                    }
                }
                _ => break,
            }
        }
    }

    let apple = |name: &str| {
        let n = name.to_ascii_lowercase();
        n.contains("airpods") || n.contains("beats") || n.contains("powerbeats")
    };
    // If a BLE Apple advertiser duplicates a connected Classic AirPods entry,
    // keep only the Classic one (its address is usable for AAP).
    let classic_apple: Vec<BwDeviceInfo> = found
        .values()
        .filter(|d| d.identifier.starts_with("BTHENUM\\DEV_") && apple(&d.name))
        .cloned()
        .collect();
    let mut list: Vec<BwDeviceInfo> = found
        .into_values()
        .filter(|d| is_likely_bw(&d.name) || apple(&d.name))
        .filter(|d| {
            if classic_apple.is_empty() || !apple(&d.name) || d.identifier.starts_with("BTHENUM\\DEV_") {
                return true;
            }
            let norm = |s: &str| -> String {
                s.chars().filter(|c| c.is_ascii_alphanumeric()).flat_map(char::to_lowercase).collect()
            };
            let n = norm(&d.name);
            !classic_apple.iter().any(|c| {
                let cn = norm(&c.name);
                !n.is_empty() && !cn.is_empty() && (cn.contains(&n) || n.contains(&cn))
            })
        })
        .collect();
    // The same headphone can appear twice (connected instance + advertiser) under
    // different WinRT identifiers; keep one entry per address (or name), preferring
    // the connected one.
    list.sort_by_key(|d| (!d.connected, std::cmp::Reverse(d.rssi.unwrap_or(i16::MIN))));
    let mut seen: Vec<(String, String)> = Vec::new();
    list.retain(|d| {
        let key = if d.address.is_empty() {
            (String::new(), d.name.to_lowercase())
        } else {
            (d.address.clone(), String::new())
        };
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });
    Ok(list)
}

async fn discover_target(
    adapter: &Adapter,
    selector: Option<&str>,
    scan_timeout: Duration,
) -> Option<(Device, BwDeviceInfo)> {
    let sel = selector.unwrap_or("auto");

    if let Ok(devices) = adapter.connected_devices().await {
        for d in devices {
            let info = summarize(&d, None, None).await;
            if matches_selector(&info, sel) {
                return Some((d, info));
            }
        }
    }

    let mut ads = adapter.scan(&[]).await.ok()?;
    let deadline = tokio::time::Instant::now() + scan_timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, ads.next()).await {
            Ok(Some(adv)) => {
                let adv_name = adv.adv_data.local_name.clone();
                let info = summarize(&adv.device, adv.rssi, adv_name.as_deref()).await;
                if matches_selector(&info, sel) {
                    return Some((adv.device, info));
                }
            }
            _ => return None,
        }
    }
}

/// An open Bowers & Wilkins control session over BLE GATT.
pub struct BwSession {
    adapter: Adapter,
    handle: Device,
    request: Characteristic,
    request_props: CharacteristicProperties,
    pending: Arc<Mutex<HashMap<PendingKey, VecDeque<oneshot::Sender<BWRPCMessage>>>>>,
    events: broadcast::Sender<BWRPCMessage>,
    reader: Option<tokio::task::JoinHandle<()>>,
    closed: Arc<AtomicBool>,
    pub info: BwDeviceInfo,
}

impl BwSession {
    /// Opens a GATT session to a Bowers & Wilkins headphone.
    ///
    /// `selector` is a name fragment, a WinRT device identifier, or `None` for the
    /// first connected/scanning B&W device.
    pub async fn connect(selector: Option<&str>) -> Result<Self, BwTransportError> {
        let adapter = default_adapter().await?;
        let (handle, info) = discover_target(&adapter, selector, Duration::from_secs(12))
            .await
            .ok_or_else(|| {
                BwTransportError::NotFound(format!(
                    "{} (pair the headphone in Windows Settings first, wake it, and keep the B&W Music app closed)",
                    selector.unwrap_or("Px7")
                ))
            })?;

        if !handle.is_connected().await {
            tokio::time::timeout(Duration::from_secs(15), adapter.connect_device(&handle))
                .await
                .map_err(|_| BwTransportError::Connect("timed out".to_string()))?
                .map_err(|e| BwTransportError::Connect(e.to_string()))?;
        }

        let debug = std::env::var_os("RESONATE_DEBUG_GATT").is_some();
        let req_uuid = Uuid::parse_str(BW_REQUEST_UUID).expect("valid request uuid");
        let resp_uuid = Uuid::parse_str(BW_RESPONSE_UUID).expect("valid response uuid");
        let evt_uuid = Uuid::parse_str(BW_NOTIFICATION_UUID).expect("valid notification uuid");

        // WinRT GATT discovery can come back partially populated right after a
        // fresh connect (cache warming / attribute read timeouts), so retry the
        // full service + characteristic walk a few times before giving up.
        let mut request: Option<(Characteristic, CharacteristicProperties)> = None;
        let mut response: Option<(Characteristic, CharacteristicProperties)> = None;
        let mut event: Option<(Characteristic, CharacteristicProperties)> = None;
        let mut last_error = String::new();

        for attempt in 1..=4u32 {
            let services = match handle.discover_services().await {
                Ok(s) => s,
                Err(e) => {
                    last_error = format!("service discovery: {e}");
                    if debug {
                        eprintln!("[bw gatt] attempt {attempt}: service discovery failed: {e}");
                    }
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    continue;
                }
            };
            for service in &services {
                let svc_uuid = service.uuid();
                match service.discover_characteristics().await {
                    Ok(chars) => {
                        for ch in chars {
                            let uuid = ch.uuid();
                            let Ok(props) = ch.properties().await else {
                                if debug {
                                    eprintln!("[bw gatt] {svc_uuid} char {uuid}: properties() failed");
                                }
                                continue;
                            };
                            if debug {
                                eprintln!(
                                    "[bw gatt] {svc_uuid} char {uuid} write={} write_no_resp={} notify={} indicate={}",
                                    props.write, props.write_without_response, props.notify, props.indicate
                                );
                            }
                            if uuid == req_uuid {
                                request = Some((ch, props));
                            } else if uuid == resp_uuid {
                                response = Some((ch, props));
                            } else if uuid == evt_uuid {
                                event = Some((ch, props));
                            }
                        }
                    }
                    Err(e) => {
                        last_error = format!("characteristics of {svc_uuid}: {e}");
                        if debug {
                            eprintln!("[bw gatt] attempt {attempt}: service {svc_uuid} characteristics failed: {e}");
                        }
                    }
                }
            }
            if request.is_some() && response.is_some() {
                break;
            }
            if debug {
                eprintln!(
                    "[bw gatt] attempt {attempt}: incomplete discovery (request={}, response={}, event={}); services={}",
                    request.is_some(),
                    response.is_some(),
                    event.is_some(),
                    services.len()
                );
            }
            if attempt < 4 {
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
        }

        let hint = if last_error.to_ascii_lowercase().contains("denied") {
            "; access was denied: disconnect the headphone from your phone or the B&W Music app, then remove it in Windows Settings → Bluetooth & devices and pair it again"
        } else {
            ""
        };
        let (request, request_props) = request.ok_or_else(|| {
            BwTransportError::MissingCharacteristic(format!(
                "request {BW_REQUEST_UUID} ({last_error}{hint})"
            ))
        })?;
        let (response, response_props) = response.ok_or_else(|| {
            BwTransportError::MissingCharacteristic(format!(
                "response {BW_RESPONSE_UUID} ({last_error}{hint})"
            ))
        })?;
        if !request_props.write && !request_props.write_without_response {
            return Err(BwTransportError::MissingCharacteristic(
                "request characteristic is not writable".to_string(),
            ));
        }
        if !response_props.notify && !response_props.indicate {
            return Err(BwTransportError::MissingCharacteristic(
                "response characteristic cannot notify/indicate".to_string(),
            ));
        }

        let event_ch = event.and_then(|(ch, props)| {
            if props.notify || props.indicate { Some(ch) } else { None }
        });

        let pending: Arc<Mutex<HashMap<PendingKey, VecDeque<oneshot::Sender<BWRPCMessage>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (events, _) = broadcast::channel::<BWRPCMessage>(32);
        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<BWRPCMessage>();
        let closed = Arc::new(AtomicBool::new(false));

        // Subscriptions must be created and consumed inside one task: the
        // notification streams borrow their `Characteristic`, so the task owns
        // both the characteristics and the streams until the link drops.
        {
            let in_tx = in_tx.clone();
            let closed = closed.clone();
            tokio::spawn(async move {
                let resp_uuid = response.uuid();
                let resp_stream = match response.notify().await {
                    Ok(s) => s.map(move |r| r.map(|v| (resp_uuid, v))),
                    Err(e) => {
                        eprintln!("[bw] failed to subscribe to response characteristic: {e}");
                        closed.store(true, Ordering::SeqCst);
                        return;
                    }
                };
                match event_ch {
                    Some(ev_ch) => {
                        let evt_uuid = ev_ch.uuid();
                        match ev_ch.notify().await {
                            Ok(ev_stream) => {
                                let ev_stream = ev_stream.map(move |r| r.map(|v| (evt_uuid, v)));
                                let mut merged = futures::stream::select(resp_stream, ev_stream);
                                while let Some(item) = merged.next().await {
                                    match item {
                                        Ok((_uuid, bytes)) => match BWRPC::decode(&bytes) {
                                            Ok(msg) => {
                                                if in_tx.send(msg).is_err() {
                                                    break;
                                                }
                                            }
                                            Err(e) => eprintln!("[bw] ignoring undecodable frame: {e}"),
                                        },
                                        Err(e) => {
                                            eprintln!("[bw] notification stream error: {e}");
                                            break;
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                eprintln!("[bw] failed to subscribe to notification characteristic: {e}");
                                let mut resp_stream = resp_stream;
                                while let Some(item) = resp_stream.next().await {
                                    match item {
                                        Ok((_uuid, bytes)) => {
                                            if let Ok(msg) = BWRPC::decode(&bytes) {
                                                if in_tx.send(msg).is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        let mut resp_stream = resp_stream;
                        while let Some(item) = resp_stream.next().await {
                            match item {
                                Ok((_uuid, bytes)) => match BWRPC::decode(&bytes) {
                                    Ok(msg) => {
                                        if in_tx.send(msg).is_err() {
                                            break;
                                        }
                                    }
                                    Err(e) => eprintln!("[bw] ignoring undecodable frame: {e}"),
                                },
                                Err(e) => {
                                    eprintln!("[bw] notification stream error: {e}");
                                    break;
                                }
                            }
                        }
                    }
                }
                closed.store(true, Ordering::SeqCst);
            });
        }

        // Dispatcher: route responses to waiters, notifications to broadcast.
        let reader = {
            let pending = pending.clone();
            let events = events.clone();
            tokio::spawn(async move {
                while let Some(msg) = in_rx.recv().await {
                    match msg.kind {
                        BWRPCMessageKind::Response => {
                            let key = (msg.command.namespace, msg.command.id);
                            let mut pending = pending.lock().await;
                            if let Some(q) = pending.get_mut(&key) {
                                // Skip waiters whose request already timed out: the
                                // response belongs to the next live one.
                                while let Some(tx) = q.pop_front() {
                                    if !tx.is_closed() {
                                        let _ = tx.send(msg);
                                        break;
                                    }
                                }
                            }
                        }
                        BWRPCMessageKind::Notification => {
                            let _ = events.send(msg);
                        }
                    }
                }
            })
        };

        Ok(Self {
            adapter,
            handle,
            request,
            request_props,
            pending,
            events,
            reader: Some(reader),
            closed,
            info,
        })
    }

    /// Subscribes to unsolicited RPC notifications (battery, ANC button presses, ...).
    pub fn subscribe_events(&self) -> broadcast::Receiver<BWRPCMessage> {
        self.events.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Writes one already-encoded RPC frame to the request characteristic.
    async fn write_packet(&self, packet: &[u8]) -> Result<(), BwTransportError> {
        let write = async {
            if self.request_props.write {
                self.request.write(packet).await
            } else {
                self.request.write_without_response(packet).await
            }
        };
        match tokio::time::timeout(WRITE_TIMEOUT, write).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(BwTransportError::Write(e.to_string())),
            Err(_) => Err(BwTransportError::Write("timed out".to_string())),
        }
    }

    /// Sends an RPC request and waits for the matching response frame.
    pub async fn send_and_wait<T: Serialize>(
        &self,
        command: BWRPCCommand,
        payload: Option<&T>,
        timeout: Duration,
    ) -> Result<BWRPCMessage, BwTransportError> {
        let packet = BWRPC::build_request(command, payload)?;
        let (tx, rx) = oneshot::channel::<BWRPCMessage>();
        let key = (command.namespace, command.id);
        self.pending
            .lock()
            .await
            .entry(key)
            .or_default()
            .push_back(tx);

        if let Err(e) = self.write_packet(&packet).await {
            // Drop only the waiter we just registered (and any other abandoned ones);
            // never clear the queue of live concurrent requests for this key.
            if let Some(q) = self.pending.lock().await.get_mut(&key) {
                q.retain(|s| !s.is_closed());
            }
            return Err(e);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(msg)) => Ok(msg),
            Ok(Err(_)) => Err(BwTransportError::ReplyTimeout(command.key())),
            Err(_) => {
                if let Some(q) = self.pending.lock().await.get_mut(&key) {
                    q.retain(|s| !s.is_closed());
                }
                Err(BwTransportError::ReplyTimeout(command.key()))
            }
        }
    }

    /// Convenience: send with the default reply timeout.
    pub async fn request<T: Serialize>(
        &self,
        command: BWRPCCommand,
        payload: Option<&T>,
    ) -> Result<BWRPCMessage, BwTransportError> {
        self.send_and_wait(command, payload, DEFAULT_REPLY_TIMEOUT)
            .await
    }

    /// Sends a GET/simple request without a payload.
    pub async fn get(&self, command: BWRPCCommand) -> Result<BWRPCMessage, BwTransportError> {
        self.send_and_wait::<()>(command, None, DEFAULT_REPLY_TIMEOUT)
            .await
    }

    /// Disconnects the BLE link and stops the reader tasks.
    pub async fn disconnect(mut self) {
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
        if self.handle.is_connected().await {
            let _ = self.adapter.disconnect_device(&self.handle).await;
        }
    }
}

impl Drop for BwSession {
    fn drop(&mut self) {
        if let Some(reader) = self.reader.take() {
            reader.abort();
        }
    }
}

// Keep BWRPCatalog referenced so the import is obviously intentional in docs builds.
#[allow(dead_code)]
fn _catalog_is_used() -> BWRPCCommand {
    BWRPCatalog::ANC_GET
}
