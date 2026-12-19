//! Resonate GUI for Windows (egui/eframe).
//!
//! A small dark dashboard that talks to the `resonate` daemon over the same
//! named pipe as the CLI. All controls send requests through the daemon and the
//! UI only reflects state that the daemon confirmed by read-back.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Color32, RichText};
use resonate_win::ipc::{self, Request};
use serde_json::Value;
use tokio::sync::mpsc;

const ACCENT: Color32 = Color32::from_rgb(64, 200, 180);
const WARN: Color32 = Color32::from_rgb(240, 180, 80);
const BAD: Color32 = Color32::from_rgb(235, 100, 100);
const MUTED: Color32 = Color32::from_rgb(140, 150, 160);
const CARD: Color32 = Color32::from_rgb(30, 34, 40);
const CARD_BORDER: Color32 = Color32::from_rgb(52, 58, 66);

#[derive(Default)]
struct Shared {
    status: Option<Value>,
    last_message: String,
    last_ok: bool,
    busy: u32,
    devices: Vec<Value>,
    scanning: bool,
    daemon_ready: bool,
    // Auto-connect runs quietly in the background; keep its error separate so it
    // never clobbers the message from a user action, and never run two at once.
    auto_connect_error: Option<String>,
    quiet_in_flight: bool,
    // Live tone controls: one EQ request in flight at a time; after it returns,
    // ignore polled values briefly so a stale status cannot snap the sliders back.
    tone_in_flight: bool,
    tone_hold_until: Option<Instant>,
    tone_failures: u32,
}

enum UiCmd {
    Run { command: String, args: Vec<String>, quiet: bool },
    Devices,
    /// Live tone update. Sends only the bands that changed.
    SetTone { bass: Option<f32>, treble: Option<f32>, flat: bool },
}

const TONE_DEBOUNCE: Duration = Duration::from_millis(350);
const TONE_SETTLE: Duration = Duration::from_millis(1200);

struct Gui {
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::UnboundedSender<UiCmd>,
    // Local slider values for the tone controls (dB).
    bass_db: f32,
    treble_db: f32,
    tone_synced: bool,
    tone_dirty: bool,
    tone_dragging: bool,
    tone_last_edit: Option<Instant>,
    tone_last_failure_seen: u32,
    // Last values we sent (optimistic base for the next comparison while status polls lag behind).
    tone_assumed: Option<(f32, f32)>,
    // 5-band EQ sliders (Px7 S3 / Px8 S2 / S3), applied with the "eq" command.
    eq5_db: [f32; 5],
    eq5_synced: bool,
    eq5_dirty: bool,
    eq5_hold_until: Option<Instant>,
    show_devices: bool,
    show_help: bool,
}

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(18, 20, 24);
        visuals.window_fill = CARD;
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(40, 45, 52);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(52, 60, 70);
        visuals.widgets.active.bg_fill = Color32::from_rgb(40, 110, 102);
        visuals.selection.bg_fill = Color32::from_rgb(40, 110, 102);
        cc.egui_ctx.set_visuals(visuals);

        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, mut rx) = mpsc::unbounded_channel::<UiCmd>();
        let ctx = cc.egui_ctx.clone();
        let worker_shared = shared.clone();

        std::thread::Builder::new()
            .name("resonate-worker".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let mut s = worker_shared.lock().unwrap();
                        s.last_message = format!("Failed to start async runtime: {e}");
                        s.last_ok = false;
                        ctx.request_repaint();
                        return;
                    }
                };
                rt.block_on(async move {
                    // Wait for (or start) the daemon.
                    let mut ready = ensure_daemon().await;
                    {
                        let mut s = worker_shared.lock().unwrap();
                        s.daemon_ready = ready;
                        if !ready {
                            s.last_ok = false;
                            s.last_message = "The background service could not start. Keep resonate.exe and resonate-gui.exe in the same folder, then reopen the app.".to_string();
                        }
                    }
                    ctx.request_repaint();

                    let spawn_cmd = |cmd: UiCmd, shared: Arc<Mutex<Shared>>, ctx: egui::Context| {
                        let shared = shared.clone();
                        let ctx = ctx.clone();
                        tokio::spawn(async move {
                            match cmd {
                                UiCmd::Run { command, args, quiet } => {
                                    if !quiet {
                                        shared.lock().unwrap().busy += 1;
                                    }
                                    ctx.request_repaint();
                                    let req = Request { id: 0, command: command.clone(), args };
                                    let resp = ipc::request(&req).await;
                                    {
                                        let mut s = shared.lock().unwrap();
                                        if !quiet {
                                            s.busy = s.busy.saturating_sub(1);
                                            match resp {
                                                Ok(r) => {
                                                    s.last_ok = r.ok;
                                                    s.last_message = r.message;
                                                }
                                                Err(e) => {
                                                    s.last_ok = false;
                                                    s.last_message = format!("IPC error: {e}");
                                                }
                                            }
                                        } else {
                                            // Background auto-connect: keep its outcome out of the
                                            // user-facing message bar.
                                            s.quiet_in_flight = false;
                                            s.auto_connect_error = match resp {
                                                Ok(r) if !r.ok => Some(r.message),
                                                Ok(_) => None,
                                                Err(e) => Some(format!("IPC error: {e}")),
                                            };
                                        }
                                    }
                                    ctx.request_repaint();
                                }
                                UiCmd::SetTone { bass, treble, flat } => {
                                    let mut args: Vec<String> = Vec::new();
                                    if flat {
                                        args.push("flat".to_string());
                                    } else {
                                        if let Some(b) = bass {
                                            args.push(format!("bass {b:.1}"));
                                        }
                                        if let Some(t) = treble {
                                            args.push(format!("treble {t:.1}"));
                                        }
                                    }
                                    if args.is_empty() {
                                        let mut s = shared.lock().unwrap();
                                        s.tone_in_flight = false;
                                        drop(s);
                                        ctx.request_repaint();
                                        return;
                                    }
                                    let req = Request { id: 0, command: "eq".into(), args };
                                    let resp = ipc::request(&req).await;
                                    {
                                        let mut s = shared.lock().unwrap();
                                        s.tone_in_flight = false;
                                        s.tone_hold_until = Some(Instant::now() + TONE_SETTLE);
                                        match resp {
                                            Ok(r) => {
                                                s.last_ok = r.ok;
                                                s.last_message = r.message;
                                                if !r.ok {
                                                    s.tone_failures = s.tone_failures.wrapping_add(1);
                                                }
                                            }
                                            Err(e) => {
                                                s.last_ok = false;
                                                s.last_message = format!("IPC error: {e}");
                                                s.tone_failures = s.tone_failures.wrapping_add(1);
                                            }
                                        }
                                    }
                                    ctx.request_repaint();
                                }
                                UiCmd::Devices => {
                                    shared.lock().unwrap().scanning = true;
                                    ctx.request_repaint();
                                    let req = Request { id: 0, command: "devices".into(), args: Vec::new() };
                                    let resp = ipc::request(&req).await;
                                    {
                                        let mut s = shared.lock().unwrap();
                                        s.scanning = false;
                                        match resp {
                                            Ok(r) if r.ok => {
                                                if let Some(Value::Array(arr)) = r.data {
                                                    s.devices = arr;
                                                }
                                                s.last_ok = true;
                                                s.last_message = r.message;
                                            }
                                            Ok(r) => {
                                                s.last_ok = false;
                                                s.last_message = r.message;
                                            }
                                            Err(e) => {
                                                s.last_ok = false;
                                                s.last_message = format!("IPC error: {e}");
                                            }
                                        }
                                    }
                                    ctx.request_repaint();
                                }
                            }
                        });
                    };

                    let mut tick = tokio::time::interval(Duration::from_millis(700));
                    let mut next_auto_connect = tokio::time::Instant::now();
                    let mut daemon_retry = tokio::time::Instant::now() + Duration::from_secs(3);

                    loop {
                        tokio::select! {
                            maybe = rx.recv() => {
                                match maybe {
                                    Some(cmd) => spawn_cmd(cmd, worker_shared.clone(), ctx.clone()),
                                    None => break,
                                }
                            }
                            _ = tick.tick() => {
                                if !ready && tokio::time::Instant::now() >= daemon_retry {
                                    ready = ensure_daemon().await;
                                    worker_shared.lock().unwrap().daemon_ready = ready;
                                    daemon_retry = tokio::time::Instant::now() + Duration::from_secs(5);
                                }
                                if !ready {
                                    ctx.request_repaint();
                                    continue;
                                }
                                let req = Request { id: 0, command: "status".into(), args: Vec::new() };
                                match ipc::request(&req).await {
                                    Ok(resp) if resp.ok && resp.data.is_some() => {
                                        let data = resp.data.unwrap();
                                        let connected = data["connected"].as_bool().unwrap_or(false);
                                        {
                                            let mut s = worker_shared.lock().unwrap();
                                            s.status = Some(data);
                                        }
                                        ctx.request_repaint();
                                        // Auto-connect on launch and auto-reconnect if the daemon or headphone restarts.
                                        if connected {
                                            next_auto_connect = tokio::time::Instant::now() + Duration::from_secs(2);
                                        } else if tokio::time::Instant::now() >= next_auto_connect
                                            && !worker_shared.lock().unwrap().quiet_in_flight
                                        {
                                            next_auto_connect = tokio::time::Instant::now() + Duration::from_secs(20);
                                            worker_shared.lock().unwrap().quiet_in_flight = true;
                                            spawn_cmd(UiCmd::Run { command: "connect".into(), args: Vec::new(), quiet: true }, worker_shared.clone(), ctx.clone());
                                        }
                                    }
                                    _ => {
                                        // The daemon went away: drop stale state and retry it soon.
                                        worker_shared.lock().unwrap().daemon_ready = false;
                                        worker_shared.lock().unwrap().status = None;
                                        ready = false;
                                        daemon_retry = tokio::time::Instant::now() + Duration::from_secs(5);
                                        ctx.request_repaint();
                                    }
                                }
                            }
                        }
                    }
                });
            })
            .expect("spawn worker thread");

        Self {
            shared,
            tx,
            bass_db: 0.0,
            treble_db: 0.0,
            tone_synced: false,
            tone_dirty: false,
            tone_dragging: false,
            tone_last_edit: None,
            tone_last_failure_seen: 0,
            tone_assumed: None,
            eq5_db: [0.0; 5],
            eq5_synced: false,
            eq5_dirty: false,
            eq5_hold_until: None,
            show_devices: false,
            show_help: false,
        }
    }

    fn send(&self, command: &str, args: &[&str]) {
        let _ = self.tx.send(UiCmd::Run {
            command: command.to_string(),
            args: args.iter().map(|s| s.to_string()).collect(),
            quiet: false,
        });
    }

    fn sync_tone(&mut self, status: &Value) {
        let bass = status["bwBass"].as_f64().map(|v| (v / 10.0) as f32);
        let treble = status["bwTreble"].as_f64().map(|v| (v / 10.0) as f32);
        if bass.is_some() || treble.is_some() {
            // Only overwrite the bands that were actually reported: a missing field
            // must not snap a valid slider to 0 dB.
            if let Some(b) = bass {
                self.bass_db = b;
            }
            if let Some(t) = treble {
                self.treble_db = t;
            }
            self.tone_synced = true;
            self.tone_dirty = false;
            self.tone_assumed = None;
        }
    }

    fn sync_eq5(&mut self, status: &Value) {
        if let Some(arr) = status["bwEqBands"].as_array() {
            if arr.len() >= 5 {
                for i in 0..5 {
                    self.eq5_db[i] = (arr[i].as_f64().unwrap_or(0.0) / 10.0) as f32;
                }
                self.eq5_synced = true;
                self.eq5_dirty = false;
            }
        }
    }
}

/// Finds `resonate.exe` next to this GUI binary and makes sure the daemon is up.
async fn ensure_daemon() -> bool {
    if ipc::daemon_alive().await {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let mut candidates = vec![dir.join("resonate.exe")];
    if let Some(path) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&path) {
            candidates.push(p.join("resonate.exe"));
        }
    }
    let daemon_exe = candidates.into_iter().find(|p| p.exists());
    if let Some(daemon_exe) = daemon_exe {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let _ = std::process::Command::new(daemon_exe)
                .arg("daemon")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW)
                .spawn();
        }
        #[cfg(not(windows))]
        {
            let _ = std::process::Command::new(daemon_exe).arg("daemon").spawn();
        }
        for _ in 0..50 {
            if ipc::daemon_alive().await {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
    false
}

fn mode_label(mode: &str) -> &'static str {
    match mode {
        "anc" | "noise_cancellation" => "Noise Cancellation",
        "transparency" | "ambient" => "Transparency",
        "adaptive" => "Adaptive",
        "off" => "Off",
        _ => "Unknown",
    }
}

fn path_label(path: &str) -> &'static str {
    match path {
        "usb_audio" => "Wired · USB-C audio",
        "bt_a2dp" => "Wireless · Bluetooth A2DP",
        "analog" => "Wired · 3.5 mm analog",
        _ => "No audio path",
    }
}

fn sensitivity_label(v: i64) -> &'static str {
    match v {
        1 => "Low",
        2 => "Normal",
        3 => "High",
        _ => "Unknown",
    }
}

fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(10.0)
        .inner_margin(egui::Margin::same(14))
        .outer_margin(egui::Margin::symmetric(0, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(13.0).color(MUTED).strong());
            ui.add_space(6.0);
            add(ui)
        })
        .inner
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.22))
        .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.8)))
        .corner_radius(12.0)
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).size(13.0).strong());
        });
}

impl eframe::App for Gui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(250));

        let (status, busy, last_message, last_ok, daemon_ready, devices, scanning, tone_in_flight, tone_hold_until, tone_failures, auto_connect_error) = {
            let s = self.shared.lock().unwrap();
            (
                s.status.clone(),
                s.busy,
                s.last_message.clone(),
                s.last_ok,
                s.daemon_ready,
                s.devices.clone(),
                s.scanning,
                s.tone_in_flight,
                s.tone_hold_until,
                s.tone_failures,
                s.auto_connect_error.clone(),
            )
        };
        let status = status.unwrap_or(Value::Null);
        let connected = status["connected"].as_bool().unwrap_or(false) && !status["deviceName"].as_str().unwrap_or("").is_empty();
        let vendor = status["vendor"].as_str().unwrap_or("").to_string();
        let is_bw = vendor == "Bowers & Wilkins";
        let bw_class = status["bwClass"].as_str().unwrap_or("").to_string();
        let is_five_band = bw_class == "five_band";
        let device_name = status["deviceName"].as_str().unwrap_or("").to_string();
        let audio_path = status["audioPath"].as_str().unwrap_or("disconnected").to_string();
        let wired = matches!(audio_path.as_str(), "usb_audio" | "analog");
        let battery = status["batteryPercent"].as_i64();
        let charging = status["isCharging"].as_bool().unwrap_or(false);
        let noise_mode = status["noiseMode"].as_str().unwrap_or("off").to_string();
        let ear_detection = status["earDetection"].as_bool().unwrap_or(false);
        let wear_sens = status["wearSensitivity"].as_i64().unwrap_or(0);
        let standby = status["standbyMinutes"].as_i64().unwrap_or(0);
        let action_button = status["actionButton"].as_str().unwrap_or("anc").to_string();
        let audio_detail = status["audioDetail"].as_str().unwrap_or("").to_string();
        let eq_preset = status["equalizerPreset"].as_str().unwrap_or("").to_string();

        let now = Instant::now();
        let tone_hold_active = tone_in_flight
            || tone_hold_until.map(|t| now < t).unwrap_or(false);
        let confirmed_bass = status["bwBass"].as_f64().map(|v| (v / 10.0) as f32);
        let confirmed_treble = status["bwTreble"].as_f64().map(|v| (v / 10.0) as f32);

        if !connected {
            self.tone_synced = false;
            self.tone_dirty = false;
            self.tone_dragging = false;
            self.tone_last_edit = None;
            self.tone_assumed = None;
            self.eq5_synced = false;
            self.eq5_dirty = false;
            self.eq5_hold_until = None;
        } else if is_bw {
            if is_five_band {
                // 5-band models (Px7 S3 / Px8 S2 / S3): mirror read-back bands while idle.
                let hold = self.eq5_hold_until.map(|t| now < t).unwrap_or(false);
                if !self.eq5_synced || (!self.eq5_dirty && !tone_in_flight && busy == 0 && !hold) {
                    self.sync_eq5(&status);
                }
            }
            if !self.tone_synced {
                self.sync_tone(&status);
            }
            if tone_failures != self.tone_last_failure_seen {
                // The last EQ write was rejected: snap back to the confirmed values.
                self.tone_last_failure_seen = tone_failures;
                self.tone_dirty = false;
                self.tone_last_edit = None;
                self.sync_tone(&status);
            } else if !self.tone_dirty && !tone_hold_active {
                // Idle: mirror the read-back-confirmed values from the headphone.
                if let Some(b) = confirmed_bass {
                    self.bass_db = b;
                }
                if let Some(t) = confirmed_treble {
                    self.treble_db = t;
                }
                self.tone_assumed = None;
            }
            // Live apply: once the drag is released (or keyboard edits pause for
            // TONE_DEBOUNCE), send one EQ request with only the bands that changed.
            let due = self.tone_dirty
                && !tone_in_flight
                && !self.tone_dragging
                && self
                    .tone_last_edit
                    .map(|t| now.duration_since(t) >= TONE_DEBOUNCE)
                    .unwrap_or(false);
            if due {
                let base = self
                    .tone_assumed
                    .map(|(b, t)| (Some(b), Some(t)))
                    .unwrap_or((confirmed_bass, confirmed_treble));
                let bass = (Some(self.bass_db) != base.0).then_some(self.bass_db);
                let treble = (Some(self.treble_db) != base.1).then_some(self.treble_db);
                self.tone_dirty = false;
                self.tone_last_edit = None;
                if bass.is_some() || treble.is_some() {
                    self.tone_assumed = Some((self.bass_db, self.treble_db));
                    self.shared.lock().unwrap().tone_in_flight = true;
                    let _ = self.tx.send(UiCmd::SetTone { bass, treble, flat: false });
                }
            }
        }

        // ------------------------------------------------------------ header
        egui::TopBottomPanel::top("header")
            .frame(egui::Frame::new().fill(Color32::from_rgb(22, 25, 30)).inner_margin(egui::Margin::symmetric(20, 14)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Resonate").size(24.0).strong().color(Color32::WHITE));
                    ui.label(RichText::new("for Windows").size(13.0).color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if busy > 0 || tone_in_flight {
                            ui.spinner();
                            ui.label(RichText::new("Talking to headphone…").color(WARN));
                        } else if !daemon_ready {
                            pill(ui, "Daemon offline", BAD);
                        } else if connected {
                            pill(ui, "Connected", ACCENT);
                        } else {
                            pill(ui, "Not connected", MUTED);
                        }
                    });
                });
            });

        // ------------------------------------------------------------ footer (message bar)
        egui::TopBottomPanel::bottom("footer")
            .frame(egui::Frame::new().fill(Color32::from_rgb(22, 25, 30)).inner_margin(egui::Margin::symmetric(20, 10)))
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if last_message.is_empty() {
                        ui.label(RichText::new("Ready.").color(MUTED));
                    } else {
                        let color = if last_ok { Color32::from_rgb(190, 230, 220) } else { Color32::from_rgb(255, 170, 160) };
                        ui.label(RichText::new(last_message.clone()).color(color));
                    }
                });
            });

        // ------------------------------------------------------------ body
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.add_space(4.0);

                // Device / connection card
                card(ui, "DEVICE", |ui| {
                    if connected {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(device_name.clone()).size(22.0).strong());
                            let model = status["modelName"].as_str().unwrap_or("");
                            if !model.is_empty() && model != device_name {
                                ui.label(RichText::new(format!("· {model}")).size(15.0).color(MUTED));
                            }
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            let color = match audio_path.as_str() {
                                "bt_a2dp" => Color32::from_rgb(130, 180, 255),
                                "usb_audio" => ACCENT,
                                _ => MUTED,
                            };
                            pill(ui, path_label(&audio_path), color);
                            if let Some(b) = battery {
                                if b >= 0 {
                                    let text = if charging { format!("{b}% · charging") } else { format!("{b}%") };
                                    let bc = if charging { ACCENT } else if b <= 20 { BAD } else { Color32::from_rgb(190, 230, 220) };
                                    pill(ui, &text, bc);
                                }
                            }
                            if !is_bw {
                                pill(ui, "Apple · audio only", WARN);
                            }
                            if wired {
                                pill(ui, "BLE control stays active on USB-C", ACCENT);
                            }
                        });
                        if !audio_detail.is_empty() {
                            ui.add_space(6.0);
                            ui.label(RichText::new(audio_detail.clone()).size(12.0).color(MUTED));
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("Disconnect").clicked() {
                                self.send("disconnect", &[]);
                            }
                            if ui.button("Refresh").clicked() {
                                self.send("status", &[]);
                            }
                            if ui.button(if self.show_devices { "Hide devices" } else { "Scan for devices" }).clicked() {
                                self.show_devices = !self.show_devices;
                                if self.show_devices && devices.is_empty() {
                                    let _ = self.tx.send(UiCmd::Devices);
                                }
                            }
                        });
                    } else {
                        ui.label(RichText::new("Let's connect your headphone").size(22.0).strong());
                        ui.add_space(2.0);
                        ui.label(RichText::new("Resonate controls Bowers & Wilkins headphones over Bluetooth LE and shows AirPods for audio.").size(13.0).color(MUTED));
                        ui.add_space(12.0);
                        for (n, text) in [
                            ("1", "Turn the headphone on and keep it close to the PC."),
                            ("2", "Pair it once in Windows Settings → Bluetooth & devices."),
                            ("3", "Close the B&W Music app on your phone — it can hold the connection."),
                            ("4", "Press Connect headphone below."),
                        ] {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("{n}.")).strong().color(ACCENT));
                                ui.label(RichText::new(text).size(13.5));
                            });
                        }
                        ui.add_space(12.0);
                        ui.horizontal_wrapped(|ui| {
                            let btn = egui::Button::new(RichText::new("Connect headphone").strong().color(Color32::from_rgb(10, 25, 24))).fill(ACCENT).min_size(egui::vec2(0.0, 34.0));
                            if ui.add_enabled(busy == 0 && daemon_ready, btn).clicked() {
                                self.send("connect", &[]);
                            }
                            if ui.add_enabled(busy == 0 && daemon_ready, egui::Button::new("Scan for devices").min_size(egui::vec2(0.0, 34.0))).clicked() {
                                self.show_devices = true;
                                let _ = self.tx.send(UiCmd::Devices);
                            }
                            if ui.add_enabled(busy == 0, egui::Button::new(if self.show_help { "Hide help" } else { "Troubleshooting & help" })).clicked() {
                                self.show_help = !self.show_help;
                            }
                        });
                        if let Some(err) = auto_connect_error {
                            ui.add_space(6.0);
                            ui.label(RichText::new(format!("Automatic reconnect: {err}")).size(12.0).color(WARN));
                        }
                        if self.show_help {
                            ui.add_space(10.0);
                            ui.separator();
                            ui.add_space(6.0);
                            ui.label(RichText::new("Bluetooth is off or missing?").strong().size(14.0));
                            ui.label(RichText::new("Control needs Bluetooth LE. Without it you can still listen over USB-C or 3.5 mm: the wired audio path still shows up here, and the headphone's own buttons change ANC.").size(12.5).color(MUTED));
                            ui.add_space(6.0);
                            ui.label(RichText::new("“Access denied” while connecting?").strong().size(14.0));
                            ui.label(RichText::new("Another device holds the headphone's Bluetooth: turn Bluetooth off on your phone, close the B&W Music app, then remove the headphone in Windows Settings → Bluetooth & devices and pair it again.").size(12.5).color(MUTED));
                            ui.add_space(6.0);
                            ui.label(RichText::new("Connected but nothing changes?").strong().size(14.0));
                            ui.label(RichText::new("Every control is confirmed by the headphone before the screen updates. If a change is rejected, the old value snaps back and the reason appears in the bar at the bottom.").size(12.5).color(MUTED));
                            ui.add_space(8.0);
                            if ui.button("Copy diagnostics to clipboard").clicked() {
                                let diag = format!(
                                    "resonate-win\nmodel: {}\nbwClass: {bw_class}\naudioPath: {audio_path}\nlastMessage: {last_message}\nstatus: {}",
                                    status["modelName"].as_str().unwrap_or(""),
                                    serde_json::to_string_pretty(&status).unwrap_or_default()
                                );
                                ui.ctx().copy_text(diag);
                            }
                        }
                    }

                    if self.show_devices {
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(6.0);
                        if scanning || busy > 0 {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new("Scanning Bluetooth LE…").color(MUTED));
                            });
                        } else if devices.is_empty() {
                            ui.label(RichText::new("No devices seen yet. Press “Scan for devices” while the headphone is awake.").size(13.0).color(MUTED));
                        } else {
                            for d in &devices {
                                let raw_name = d["name"].as_str().unwrap_or("").to_string();
                                let shown = if raw_name.to_ascii_lowercase().contains("bwhp") {
                                    "Bowers & Wilkins headphone (LE_BWHP)".to_string()
                                } else if raw_name.is_empty() {
                                    d["identifier"].as_str().unwrap_or("Unknown").to_string()
                                } else {
                                    raw_name.clone()
                                };
                                let addr = d["address"].as_str().unwrap_or("").to_string();
                                let is_connected = d["connected"].as_bool().unwrap_or(false);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(shown).strong());
                                    if !addr.is_empty() {
                                        ui.label(RichText::new(addr).color(MUTED).size(12.0));
                                    }
                                    if is_connected {
                                        ui.label(RichText::new("connected").color(ACCENT).size(12.0));
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.add_enabled(busy == 0, egui::Button::new("Connect")).clicked() {
                                            let arg = if raw_name.is_empty() { "auto".to_string() } else { raw_name.clone() };
                                            self.send("connect", &[arg.as_str()]);
                                        }
                                    });
                                });
                            }
                        }
                    }
                });

                if !connected {
                    return;
                }

                // ------------------------------------------------ B&W panels
                if is_bw {
                    // Listening mode
                    card(ui, "LISTENING MODE · ANC", |ui| {
                        ui.horizontal(|ui| {
                            for (value, label) in [("off", "Off"), ("anc", "Noise Cancellation"), ("transparency", "Transparency")] {
                                let selected = noise_mode == value;
                                let text = if selected { RichText::new(label).strong().color(Color32::from_rgb(8, 24, 22)) } else { RichText::new(label) };
                                let btn = egui::Button::new(text).fill(if selected { ACCENT } else { Color32::from_rgb(40, 45, 52) }).min_size(egui::vec2(0.0, 34.0));
                                if ui.add_enabled(busy == 0, btn).clicked() && !selected {
                                    self.send("anc", &[value]);
                                }
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(RichText::new(format!("Current: {}", mode_label(&noise_mode))).size(12.0).color(MUTED));
                    });

                    // Tone controls / equalizer (routed by the detected B&W model class)
                    if is_five_band {
                        card(ui, "EQUALIZER · 5-BAND", |ui| {
                            let labels = ["Band 1 (low)", "Band 2", "Band 3 (mid)", "Band 4", "Band 5 (high)"];
                            for i in 0..5 {
                                ui.horizontal(|ui| {
                                    ui.label(labels[i]);
                                    let resp = ui.add(egui::Slider::new(&mut self.eq5_db[i], -6.0..=6.0).step_by(0.5).suffix(" dB"));
                                    if resp.changed() {
                                        self.eq5_dirty = true;
                                    }
                                });
                            }
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("5-band EQ · changes are sent only when you press Apply, then confirmed by read-back.").size(12.0).color(MUTED));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.add_enabled(busy == 0, egui::Button::new("Reset to flat")).clicked() {
                                        self.eq5_db = [0.0; 5];
                                        self.eq5_dirty = false;
                                        self.eq5_hold_until = Some(now + TONE_SETTLE);
                                        self.send("eq", &["flat"]);
                                    }
                                    if ui.add_enabled(busy == 0, egui::Button::new("Apply")).clicked() {
                                        let vals: Vec<String> = self.eq5_db.iter().map(|v| format!("{v:.1}")).collect();
                                        let args: Vec<&str> = vals.iter().map(String::as_str).collect();
                                        self.eq5_dirty = false;
                                        self.eq5_hold_until = Some(now + TONE_SETTLE);
                                        self.send("eq", &args);
                                    }
                                });
                            });
                            if !eq_preset.is_empty() {
                                ui.add_space(4.0);
                                ui.label(RichText::new(format!("Confirmed by headphone: {eq_preset}")).size(12.0).color(MUTED));
                            }
                        });
                    } else {
                    card(ui, "TONE CONTROLS · 2-BAND BASS / TREBLE", |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Bass");
                            let resp = ui.add(egui::Slider::new(&mut self.bass_db, -6.0..=6.0).step_by(0.5).suffix(" dB"));
                            if resp.drag_started() {
                                self.tone_dragging = true;
                            }
                            if resp.changed() {
                                self.tone_dirty = true;
                                self.tone_last_edit = Some(Instant::now());
                            }
                            if resp.drag_stopped() {
                                self.tone_dragging = false;
                                // Release = apply now (next frame), no extra debounce wait.
                                self.tone_last_edit = Some(Instant::now().checked_sub(TONE_DEBOUNCE).unwrap_or_else(Instant::now));
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("Treble");
                            let resp = ui.add(egui::Slider::new(&mut self.treble_db, -6.0..=6.0).step_by(0.5).suffix(" dB"));
                            if resp.drag_started() {
                                self.tone_dragging = true;
                            }
                            if resp.changed() {
                                self.tone_dirty = true;
                                self.tone_last_edit = Some(Instant::now());
                            }
                            if resp.drag_stopped() {
                                self.tone_dragging = false;
                                self.tone_last_edit = Some(Instant::now().checked_sub(TONE_DEBOUNCE).unwrap_or_else(Instant::now));
                            }
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if tone_in_flight {
                                ui.spinner();
                                ui.label(RichText::new("Sending to headphone and reading back…").size(12.0).color(WARN));
                            } else if self.tone_dirty {
                                ui.label(RichText::new("Release the slider (or pause) to apply.").size(12.0).color(MUTED));
                            } else {
                                ui.label(RichText::new("Live: release the slider and the change is applied and confirmed by read-back.").size(12.0).color(MUTED));
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add_enabled(busy == 0 && !tone_in_flight, egui::Button::new("Reset to flat")).clicked() {
                                    self.bass_db = 0.0;
                                    self.treble_db = 0.0;
                                    self.tone_dirty = false;
                                    self.tone_dragging = false;
                                    self.tone_last_edit = None;
                                    self.tone_assumed = Some((0.0, 0.0));
                                    self.shared.lock().unwrap().tone_in_flight = true;
                                    let _ = self.tx.send(UiCmd::SetTone { bass: None, treble: None, flat: true });
                                }
                            });
                        });
                        if !eq_preset.is_empty() {
                            ui.add_space(4.0);
                            ui.label(RichText::new(format!("Confirmed by headphone: {eq_preset}")).size(12.0).color(MUTED));
                        }
                        ui.label(RichText::new(format!("Applied once per slider release (or per 0.5 dB keyboard step), never mid-drag. {} uses 2-band bass/treble; 5-band EQ commands are never sent to it.", if device_name.is_empty() { "This headphone" } else { device_name.as_str() })).size(11.0).color(MUTED));
                    });
                    }

                    // Wear sensor
                    let mut wear_tip = "Pick a sensitivity level above to see what it does.";
                    card(ui, "WEAR DETECTION & AUTO-PAUSE", |ui| {
                        ui.label(RichText::new("Pauses your music when you take the headphones off and resumes it when you put them back on. The headphone handles this itself, so the app never fakes media keys or double-pauses.").size(12.5).color(MUTED));
                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("Wear detection").strong());
                            for (value, label, selected) in [("on", "On", ear_detection), ("off", "Off", !ear_detection)] {
                                let text = if selected { RichText::new(label).strong().color(Color32::from_rgb(8, 24, 22)) } else { RichText::new(label) };
                                let btn = egui::Button::new(text).fill(if selected { ACCENT } else { Color32::from_rgb(40, 45, 52) }).min_size(egui::vec2(62.0, 30.0));
                                if ui.add_enabled(busy == 0, btn).clicked() && !selected {
                                    self.send("wear-sensor", &[value]);
                                }
                            }
                            ui.add_space(8.0);
                            if ear_detection {
                                ui.label(RichText::new("Pauses when you take them off · resumes when you put them on").size(12.0).color(ACCENT));
                            } else {
                                ui.label(RichText::new("Off — music keeps playing when you take them off").size(12.0).color(WARN));
                            }
                        });
                        ui.add_space(10.0);
                        ui.label(RichText::new("How quickly it reacts").strong());
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            for (val, name, tip) in [
                                (1i64, "Low", "Needs a clear fit — fewest accidental pauses or resumes. Good for thick hair or glasses."),
                                (2, "Normal", "Balanced — the right choice for most people."),
                                (3, "High", "Very responsive — notices the lightest touch, so it resumes the moment you put them on."),
                            ] {
                                let selected = wear_sens == val;
                                let text = if selected { RichText::new(name).strong().color(Color32::from_rgb(8, 24, 22)) } else { RichText::new(name) };
                                let btn = egui::Button::new(text).fill(if selected { ACCENT } else { Color32::from_rgb(40, 45, 52) }).min_size(egui::vec2(78.0, 30.0));
                                if ui.add_enabled(busy == 0, btn).clicked() && !selected {
                                    self.send("wear-sensor", &[name.to_lowercase().as_str()]);
                                }
                                if selected {
                                    wear_tip = tip;
                                }
                            }
                        });
                        ui.add_space(4.0);
                        if wear_sens == 0 {
                            wear_tip = "Change the level once to read the current sensitivity from the headphones.";
                        }
                        ui.label(RichText::new(if ear_detection { wear_tip.to_string() } else { format!("{wear_tip} (Takes effect when wear detection is on.)") }).size(12.0).color(MUTED));
                        ui.add_space(4.0);
                        ui.label(RichText::new(format!("Headphones confirm: wear detection {} · {} sensitivity", if ear_detection { "on" } else { "off" }, sensitivity_label(wear_sens))).size(11.0).color(MUTED));
                    });

                    // Standby + button
                    card(ui, "STANDBY TIMER & ACTION BUTTON", |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Standby:");
                            for (mins, label) in [(0i64, "Never"), (15, "15 min"), (30, "30 min"), (60, "1 h"), (120, "2 h")] {
                                let selected = standby == mins;
                                let text = if selected { RichText::new(label).strong().color(Color32::from_rgb(8, 22, 22)) } else { RichText::new(label) };
                                let arg = if mins == 0 { "never".to_string() } else { format!("{mins}m") };
                                if ui.add_enabled(busy == 0, egui::Button::new(text).fill(if selected { ACCENT } else { Color32::from_rgb(40, 45, 52) })).clicked() && !selected {
                                    self.send("standby", &[arg.as_str()]);
                                }
                            }
                        });
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label("Action button:");
                            for (value, label) in [("anc", "ANC / Listening mode"), ("voice", "Voice assistant")] {
                                let selected = action_button == value;
                                let text = if selected { RichText::new(label).strong().color(Color32::from_rgb(8, 24, 22)) } else { RichText::new(label) };
                                if ui.add_enabled(busy == 0, egui::Button::new(text).fill(if selected { ACCENT } else { Color32::from_rgb(40, 45, 52) })).clicked() && !selected {
                                    self.send("button", &[value]);
                                }
                            }
                        });
                    });

                    // Multipoint
                    card(ui, "MULTIPOINT", |ui| {
                        if wired {
                            ui.label(RichText::new("Hidden while a wired audio path is active (USB-C / analog).").color(WARN));
                            ui.label(RichText::new("Bluetooth multipoint is a wireless feature of the headphone; switch audio to Bluetooth to list, connect or disconnect a second device.").size(12.0).color(MUTED));
                        } else {
                            ui.label(RichText::new("Manage devices paired to the headphone’s multipoint slots.").size(12.0).color(MUTED));
                            ui.add_space(6.0);
                            if ui.add_enabled(busy == 0, egui::Button::new("List paired devices")).clicked() {
                                self.send("multipoint", &["list"]);
                            }
                        }
                    });

                    // Rename
                    card(ui, "NAME", |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Local alias in this app:");
                            if ui.add_enabled(busy == 0, egui::Button::new("Use model name")).clicked() {
                                self.send("rename", &[if device_name.is_empty() { "Bowers & Wilkins headphone" } else { device_name.as_str() }]);
                            }
                        });
                        ui.label(RichText::new("B&W firmware has no rename RPC; renaming only changes the alias shown here and in the CLI.").size(11.0).color(MUTED));
                    });
                } else {
                    card(ui, "APPLE AIRPODS", |ui| {
                        ui.label(RichText::new("Audio-only session").strong().color(WARN));
                        ui.add_space(4.0);
                        ui.label(RichText::new("AirPods audio (A2DP), audio-path detection and the app's auto-pause coordinator are available. Battery, listening modes and other controls need the Apple Accessory Protocol (L2CAP PSM 0x1001), which stock Windows does not expose to user-mode programs. See docs/WINDOWS_PORT.md for the optional driver route.").size(13.0).color(MUTED));
                    });
                }

                ui.add_space(12.0);
                ui.label(RichText::new("Every change is confirmed by a read-back from the headphone before the dashboard updates.").size(11.0).color(MUTED));
            });
        });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Resonate for Windows")
            .with_inner_size([760.0, 860.0])
            .with_min_inner_size([560.0, 520.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Resonate",
        options,
        Box::new(|cc| Ok(Box::new(Gui::new(cc)))),
    )
}
