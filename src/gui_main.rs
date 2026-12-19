//! Resonate GUI for Windows (egui/eframe).
//!
//! A dark, audio-app-style dashboard that talks to the `resonate` daemon over the
//! same named pipe as the CLI. All controls send requests through the daemon and
//! the UI only reflects state that the daemon confirmed by read-back.
//!
//! Design language (references: Sony Headphones Connect, Nothing X, Sonos,
//! Apple's AirPods panel): one hero device card, oversized primary controls,
//! calm cards with a single accent colour, and plain-language copy.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Align2, Color32, FontId, RichText, Stroke};
use resonate_win::ipc::{self, Request};
use serde_json::Value;
use tokio::sync::mpsc;

// ---------------------------------------------------------------- design tokens
const BG: Color32 = Color32::from_rgb(13, 15, 18);
const SURFACE: Color32 = Color32::from_rgb(19, 22, 27);
const CARD: Color32 = Color32::from_rgb(25, 29, 36);
const CARD_INNER: Color32 = Color32::from_rgb(17, 20, 24);
const BORDER: Color32 = Color32::from_rgb(41, 47, 57);
const TEXT: Color32 = Color32::from_rgb(236, 242, 248);
const MUTED: Color32 = Color32::from_rgb(138, 149, 163);
const ACCENT: Color32 = Color32::from_rgb(70, 226, 196);
const ACCENT_DIM: Color32 = Color32::from_rgb(24, 66, 59);
const ON_ACCENT: Color32 = Color32::from_rgb(6, 22, 19);
const BLUE: Color32 = Color32::from_rgb(129, 178, 255);
const WARN: Color32 = Color32::from_rgb(245, 184, 77);
const BAD: Color32 = Color32::from_rgb(240, 112, 112);
const VIOLET: Color32 = Color32::from_rgb(182, 156, 255);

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
        apply_style(&cc.egui_ctx);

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

// ---------------------------------------------------------------- styling

fn apply_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = CARD_INNER;
    visuals.faint_bg_color = SURFACE;
    visuals.hyperlink_color = ACCENT;
    visuals.selection.bg_fill = ACCENT_DIM;
    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(34, 39, 48);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(34, 39, 48);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(44, 51, 62);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(44, 51, 62);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(66, 76, 90));
    visuals.widgets.active.bg_fill = ACCENT_DIM;
    visuals.widgets.active.weak_bg_fill = ACCENT_DIM;

    let mut style = (*ctx.style()).clone();
    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(14.0, 7.0);
    style.spacing.slider_width = 230.0;
    style.spacing.interact_size.y = 30.0;
    style.text_styles = [
        (egui::TextStyle::Heading, FontId::new(26.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Body, FontId::new(14.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Button, FontId::new(14.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Small, FontId::new(11.5, egui::FontFamily::Proportional)),
        (egui::TextStyle::Monospace, FontId::new(12.5, egui::FontFamily::Monospace)),
    ]
    .into();
    ctx.set_style(style);
}

fn card<R>(ui: &mut egui::Ui, title: Option<(&str, Color32)>, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(14.0_f32)
        .inner_margin(egui::Margin::same(16))
        .outer_margin(egui::Margin::symmetric(0, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some((t, color)) = title {
                ui.horizontal(|ui| {
                    dot(ui, color, 6.0);
                    ui.label(RichText::new(t).size(11.5).strong().color(MUTED));
                });
                ui.add_space(10.0);
            }
            add(ui)
        })
        .inner
}

fn dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(radius * 2.0 + 2.0, radius * 2.0 + 2.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

fn pulse_dot(ui: &mut egui::Ui, color: Color32) {
    let t = ui.input(|i| i.time) as f32;
    let pulse = 0.5 + 0.5 * (t * 2.2).sin();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
    let c = rect.center();
    ui.painter().circle_filled(c, 4.0, color);
    ui.painter().circle_stroke(
        c,
        4.0 + 4.0 * pulse,
        Stroke::new(1.5_f32, color.gamma_multiply(0.65 * (1.0 - pulse))),
    );
}

fn logo(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
    let c = rect.center();
    let p = ui.painter();
    p.circle_stroke(c, 12.0, Stroke::new(2.2_f32, ACCENT));
    p.circle_stroke(c, 6.5, Stroke::new(2.2_f32, ACCENT.gamma_multiply(0.55)));
    p.circle_filled(c, 2.2, ACCENT);
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.16))
        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.65)))
        .corner_radius(999.0_f32)
        .inner_margin(egui::Margin::symmetric(10, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).size(12.5).strong());
        });
}

/// A pill-shaped segmented control. `options` are (label, value, selected).
/// Returns the newly clicked value.
fn segmented(ui: &mut egui::Ui, enabled: bool, options: &[(&str, &str, bool)]) -> Option<String> {
    let mut clicked = None;
    egui::Frame::new()
        .fill(CARD_INNER)
        .corner_radius(11.0_f32)
        .inner_margin(egui::Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                for (label, value, selected) in options {
                    let text = RichText::new(*label).size(13.5);
                    let btn = if *selected {
                        egui::Button::new(text.strong().color(ON_ACCENT))
                            .fill(ACCENT)
                            .corner_radius(8.0_f32)
                    } else {
                        egui::Button::new(text.color(TEXT))
                            .fill(Color32::TRANSPARENT)
                            .corner_radius(8.0_f32)
                    };
                    if ui.add_enabled(enabled, btn.min_size(egui::vec2(0.0, 30.0))).clicked() && !*selected {
                        clicked = Some((*value).to_string());
                    }
                }
            });
        });
    clicked
}

/// Compact choice chips for longer option lists. `options` are (label, value, selected).
fn chips(ui: &mut egui::Ui, enabled: bool, options: &[(&str, &str, bool)]) -> Option<String> {
    let mut clicked = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (label, value, selected) in options {
            let text = RichText::new(*label).size(13.0);
            let btn = if *selected {
                egui::Button::new(text.strong().color(ON_ACCENT)).fill(ACCENT).corner_radius(9.0_f32)
            } else {
                egui::Button::new(text.color(TEXT))
                    .fill(Color32::from_rgb(34, 39, 48))
                    .corner_radius(9.0_f32)
            };
            if ui.add_enabled(enabled, btn.min_size(egui::vec2(0.0, 28.0))).clicked() && !*selected {
                clicked = Some((*value).to_string());
            }
        }
    });
    clicked
}

/// Battery as a painted ring with the percentage in the middle.
fn battery_ring(ui: &mut egui::Ui, percent: i64, charging: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(104.0, 104.0), egui::Sense::hover());
    let center = rect.center();
    let radius = 42.0;
    let painter = ui.painter();
    painter.circle_stroke(center, radius, Stroke::new(8.0_f32, Color32::from_rgb(37, 43, 52)));

    let frac = (percent.clamp(0, 100) as f32) / 100.0;
    let color = if charging {
        ACCENT
    } else if percent <= 20 {
        BAD
    } else if percent <= 50 {
        WARN
    } else {
        ACCENT
    };
    if frac > 0.005 {
        let start = -std::f32::consts::FRAC_PI_2;
        let sweep = frac * std::f32::consts::TAU;
        let n = ((frac * 72.0).ceil() as usize).max(2);
        let mut pts = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let a = start + sweep * (i as f32 / n as f32);
            pts.push(center + radius * egui::vec2(a.cos(), a.sin()));
        }
        painter.add(egui::Shape::line(pts, Stroke::new(8.0_f32, color)));
    }
    painter.text(
        center - egui::vec2(0.0, 7.0),
        Align2::CENTER_CENTER,
        format!("{percent}%"),
        FontId::new(23.0, egui::FontFamily::Proportional),
        TEXT,
    );
    painter.text(
        center + egui::vec2(0.0, 15.0),
        Align2::CENTER_CENTER,
        if charging { "charging" } else { "battery" },
        FontId::new(11.0, egui::FontFamily::Proportional),
        if charging { ACCENT } else { MUTED },
    );
}

/// Canned status for screenshots/previews: `RESONATE_GUI_DEMO=1` (2-band) or
/// `RESONATE_GUI_DEMO=five` (5-band). Only used when the daemon reports nothing.
fn demo_status() -> Option<Value> {
    let mode = std::env::var("RESONATE_GUI_DEMO").ok()?;
    let five = mode == "five";
    Some(serde_json::json!({
        "connected": true,
        "vendor": "Bowers & Wilkins",
        "deviceName": if five { "Bowers & Wilkins Px7 S3" } else { "Bowers & Wilkins Px7 S2e" },
        "modelName": if five { "Px7 S3" } else { "Px7 S2e" },
        "bwClass": if five { "five_band" } else { "original_px8" },
        "audioPath": "usb_audio",
        "audioDetail": "USB-C audio via 'Bowers & Wilkins Px7 S2'; WASAPI mix format 48000 Hz, 2 ch, 24 bit",
        "audioSink": "Bowers & Wilkins Px7 S2",
        "batteryPercent": 68,
        "isCharging": false,
        "noiseMode": "transparency",
        "earDetection": true,
        "wearSensitivity": 2,
        "standbyMinutes": 15,
        "actionButton": "anc",
        "bwBass": 40,
        "bwTreble": 25,
        "bwEqBands": [10, -20, 30, -10, 0],
        "bwEqMode": if five { "5band" } else { "tone" },
        "equalizerPreset": if five { "5-band EQ: [1, -2, 3, -1, 0]" } else { "Bass +4.0 dB / Treble +2.5 dB" },
    }))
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
        "usb_audio" => "Wired · USB-C",
        "bt_a2dp" => "Wireless · Bluetooth",
        "analog" => "Wired · 3.5 mm",
        _ => "No audio",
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

// ---------------------------------------------------------------- app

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
        let status = if std::env::var_os("RESONATE_GUI_DEMO").is_some() {
            demo_status().unwrap_or(Value::Null)
        } else {
            status.unwrap_or(Value::Null)
        };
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
            .frame(egui::Frame::new().fill(SURFACE).inner_margin(egui::Margin::symmetric(20, 12)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    logo(ui);
                    ui.add_space(2.0);
                    ui.label(RichText::new("Resonate").size(21.0).strong().color(TEXT));
                    ui.label(RichText::new("for Windows").size(12.5).color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if busy > 0 || tone_in_flight {
                            ui.spinner();
                            ui.label(RichText::new("Talking to headphone…").color(WARN).size(12.5));
                        } else if !daemon_ready {
                            pill(ui, "Service offline", BAD);
                        } else if connected {
                            pulse_dot(ui, ACCENT);
                            pill(ui, "Connected", ACCENT);
                        } else {
                            pill(ui, "Not connected", MUTED);
                        }
                    });
                });
            });

        // ------------------------------------------------------------ footer
        egui::TopBottomPanel::bottom("footer")
            .frame(egui::Frame::new().fill(SURFACE).inner_margin(egui::Margin::symmetric(20, 9)))
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if last_message.is_empty() {
                        ui.label(RichText::new("Ready.").color(MUTED).size(12.5));
                    } else {
                        let color = if last_ok { Color32::from_rgb(177, 224, 213) } else { Color32::from_rgb(255, 170, 160) };
                        ui.label(RichText::new(if last_ok { "›" } else { "!" }).strong().color(color));
                        ui.label(RichText::new(last_message.clone()).color(color).size(12.5));
                    }
                });
            });

        // ------------------------------------------------------------ body
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.add_space(8.0);

                // ============================================ not connected
                if !connected {
                    egui::Frame::new()
                        .fill(CARD)
                        .stroke(Stroke::new(1.0_f32, BORDER))
                        .corner_radius(18.0_f32)
                        .inner_margin(egui::Margin::same(24))
                        .outer_margin(egui::Margin::symmetric(0, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical_centered(|ui| {
                                let (rect, _) = ui.allocate_exact_size(egui::vec2(64.0, 64.0), egui::Sense::hover());
                                let c = rect.center();
                                let p = ui.painter();
                                p.circle_filled(c, 30.0, ACCENT.gamma_multiply(0.06));
                                p.circle_filled(c, 22.0, ACCENT.gamma_multiply(0.08));
                                p.circle_stroke(c, 28.0, Stroke::new(3.0_f32, ACCENT));
                                p.circle_stroke(c, 16.0, Stroke::new(3.0_f32, ACCENT.gamma_multiply(0.5)));
                                p.circle_filled(c, 5.0, ACCENT);
                                ui.add_space(8.0);
                                ui.label(RichText::new("Let's get you listening").size(26.0).strong().color(TEXT));
                                ui.label(RichText::new("Resonate controls Bowers & Wilkins headphones over Bluetooth LE and shows AirPods for audio.").size(13.5).color(MUTED));
                            });
                            ui.add_space(16.0);
                            ui.columns(2, |cols| {
                                let steps = [
                                    ("1", "Power on", "Turn the headphone on and keep it close to the PC."),
                                    ("2", "Pair once", "Windows Settings › Bluetooth & devices › Add device."),
                                    ("3", "Free it up", "Close the B&W Music app and disconnect your phone."),
                                    ("4", "Connect", "Press the button below; everything else is automatic."),
                                ];
                                for (i, (n, title, text)) in steps.iter().enumerate() {
                                    let col = &mut cols[i % 2];
                                    egui::Frame::new()
                                        .fill(CARD_INNER)
                                        .corner_radius(12.0_f32)
                                        .inner_margin(egui::Margin::same(12))
                                        .outer_margin(egui::Margin::symmetric(0, 4))
                                        .show(col, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                egui::Frame::new()
                                                    .fill(ACCENT_DIM)
                                                    .corner_radius(999.0_f32)
                                                    .inner_margin(egui::Margin::symmetric(8, 2))
                                                    .show(ui, |ui| {
                                                        ui.label(RichText::new(*n).strong().color(ACCENT).size(12.0));
                                                    });
                                                ui.label(RichText::new(*title).strong().size(14.0).color(TEXT));
                                            });
                                            ui.label(RichText::new(*text).size(12.5).color(MUTED));
                                        });
                                }
                            });
                            ui.add_space(14.0);
                            ui.horizontal_wrapped(|ui| {
                                let btn = egui::Button::new(RichText::new("Connect headphone").strong().color(ON_ACCENT))
                                    .fill(ACCENT)
                                    .corner_radius(10.0_f32)
                                    .min_size(egui::vec2(0.0, 36.0));
                                if ui.add_enabled(busy == 0 && daemon_ready, btn).clicked() {
                                    self.send("connect", &[]);
                                }
                                let scan = egui::Button::new(RichText::new("Scan for devices").color(TEXT))
                                    .fill(Color32::from_rgb(34, 39, 48))
                                    .corner_radius(10.0_f32)
                                    .min_size(egui::vec2(0.0, 36.0));
                                if ui.add_enabled(busy == 0 && daemon_ready, scan).clicked() {
                                    self.show_devices = true;
                                    let _ = self.tx.send(UiCmd::Devices);
                                }
                                let help = egui::Button::new(
                                    RichText::new(if self.show_help { "Hide help" } else { "Troubleshooting & help" }).color(MUTED),
                                )
                                .fill(Color32::TRANSPARENT);
                                if ui.add_enabled(busy == 0, help).clicked() {
                                    self.show_help = !self.show_help;
                                }
                            });
                            if let Some(err) = auto_connect_error {
                                ui.add_space(8.0);
                                ui.label(RichText::new(format!("Automatic reconnect: {err}")).size(12.0).color(WARN));
                            }
                        });

                    if self.show_help {
                        card(ui, Some(("TROUBLESHOOTING", WARN)), |ui| {
                            for (title, text) in [
                                ("Bluetooth is off or missing?", "Control needs Bluetooth LE. Without it you can still listen over USB-C or 3.5 mm: the wired audio path still shows up here, and the headphone's own buttons change ANC."),
                                ("“Access denied” while connecting?", "Another device holds the headphone's Bluetooth: turn Bluetooth off on your phone, close the B&W Music app, then remove the headphone in Windows Settings › Bluetooth & devices and pair it again."),
                                ("Connected but nothing changes?", "Every control is confirmed by the headphone before the screen updates. If a change is rejected, the old value snaps back and the reason appears in the bar at the bottom."),
                            ] {
                                ui.label(RichText::new(title).strong().size(14.0).color(TEXT));
                                ui.label(RichText::new(text).size(12.5).color(MUTED));
                                ui.add_space(8.0);
                            }
                            if ui.button("Copy diagnostics to clipboard").clicked() {
                                let diag = format!(
                                    "resonate-win\nmodel: {}\nbwClass: {bw_class}\naudioPath: {audio_path}\nlastMessage: {last_message}\nstatus: {}",
                                    status["modelName"].as_str().unwrap_or(""),
                                    serde_json::to_string_pretty(&status).unwrap_or_default()
                                );
                                ui.ctx().copy_text(diag);
                            }
                        });
                    }

                    self.devices_card(ui, &devices, scanning, busy);

                    ui.add_space(10.0);
                    ui.label(RichText::new("Every change is confirmed by a read-back from the headphone before the dashboard updates.").size(11.0).color(MUTED));
                    return;
                }

                // ============================================ connected
                // Hero device card.
                egui::Frame::new()
                    .fill(CARD)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(16.0_f32)
                    .inner_margin(egui::Margin::same(18))
                    .outer_margin(egui::Margin::symmetric(0, 5))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new(device_name.clone()).size(26.0).strong().color(TEXT));
                                let model = status["modelName"].as_str().unwrap_or("");
                                ui.horizontal_wrapped(|ui| {
                                    if !model.is_empty() {
                                        pill(ui, model, VIOLET);
                                    }
                                    let path_color = match audio_path.as_str() {
                                        "bt_a2dp" => BLUE,
                                        "usb_audio" => ACCENT,
                                        _ => MUTED,
                                    };
                                    pill(ui, path_label(&audio_path), path_color);
                                    if !is_bw {
                                        pill(ui, "Apple · audio only", WARN);
                                    }
                                    if wired {
                                        pill(ui, "BLE control active on USB-C", ACCENT);
                                    }
                                });
                                if !audio_detail.is_empty() {
                                    ui.add_space(4.0);
                                    ui.label(RichText::new(audio_detail.clone()).size(11.5).color(MUTED));
                                }
                            });
                            if let Some(b) = battery {
                                if b >= 0 {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        battery_ring(ui, b, charging);
                                    });
                                }
                            }
                        });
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
                    });

                self.devices_card(ui, &devices, scanning, busy);

                // ------------------------------------------------ B&W panels
                if is_bw {
                    // Listening mode.
                    card(ui, Some(("LISTENING MODE", ACCENT)), |ui| {
                        if let Some(mode) = segmented(
                            ui,
                            busy == 0,
                            &[
                                ("Off", "off", noise_mode == "off"),
                                ("Noise cancellation", "anc", noise_mode == "anc" || noise_mode == "noise_cancellation"),
                                ("Transparency", "transparency", noise_mode == "transparency" || noise_mode == "ambient"),
                            ],
                        ) {
                            self.send("anc", &[mode.as_str()]);
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new(format!("Current: {}", mode_label(&noise_mode))).size(11.5).color(MUTED));
                    });

                    // Equalizer.
                    if is_five_band {
                        card(ui, Some(("EQUALIZER · 5-BAND", ACCENT)), |ui| {
                            let labels = ["Low", "Low-mid", "Mid", "High-mid", "High"];
                            for i in 0..5 {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(labels[i]).size(13.0).color(TEXT));
                                    let resp = ui.add(egui::Slider::new(&mut self.eq5_db[i], -6.0..=6.0).step_by(0.5));
                                    if resp.changed() {
                                        self.eq5_dirty = true;
                                    }
                                    let db = self.eq5_db[i];
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        ui.label(RichText::new(format!("{db:+.1} dB")).size(12.0).color(ACCENT).monospace());
                                    });
                                });
                            }
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("Sent only when you press Apply, then confirmed by read-back.").size(11.5).color(MUTED));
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
                                ui.label(RichText::new(format!("Confirmed by headphone: {eq_preset}")).size(11.5).color(MUTED));
                            }
                        });
                    } else {
                        card(ui, Some(("TONE · BASS / TREBLE", ACCENT)), |ui| {
                            for (label, value) in [("Bass", &mut self.bass_db), ("Treble", &mut self.treble_db)] {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(label).size(13.0).color(TEXT));
                                    let resp = ui.add(egui::Slider::new(value, -6.0..=6.0).step_by(0.5));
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
                                    let db = *value;
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        ui.label(RichText::new(format!("{db:+.1} dB")).size(12.0).color(ACCENT).monospace());
                                    });
                                });
                            }
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if tone_in_flight {
                                    ui.spinner();
                                    ui.label(RichText::new("Sending to headphone and reading back…").size(11.5).color(WARN));
                                } else if self.tone_dirty {
                                    ui.label(RichText::new("Release the slider (or pause) to apply.").size(11.5).color(MUTED));
                                } else {
                                    ui.label(RichText::new("Live: release the slider and the change is applied and confirmed.").size(11.5).color(MUTED));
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
                                ui.label(RichText::new(format!("Confirmed by headphone: {eq_preset}")).size(11.5).color(MUTED));
                            }
                            ui.label(RichText::new(format!("Applied once per slider release, never mid-drag. {} uses 2-band bass/treble; 5-band EQ commands are never sent to it.", if device_name.is_empty() { "This headphone" } else { device_name.as_str() })).size(10.5).color(MUTED));
                        });
                    }

                    // Wear detection.
                    let mut wear_tip = "Pick a sensitivity level above to see what it does.";
                    card(ui, Some(("WEAR DETECTION & AUTO-PAUSE", ACCENT)), |ui| {
                        ui.label(RichText::new("Pauses your music when you take the headphones off and resumes it when you put them back on. The headphone handles this itself, so the app never fakes media keys or double-pauses.").size(12.0).color(MUTED));
                        ui.add_space(10.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("Wear detection").strong().size(13.5).color(TEXT));
                            if let Some(v) = segmented(ui, busy == 0, &[("On", "on", ear_detection), ("Off", "off", !ear_detection)]) {
                                self.send("wear-sensor", &[v.as_str()]);
                            }
                            ui.add_space(6.0);
                            if ear_detection {
                                ui.label(RichText::new("Pauses when off · resumes when on").size(12.0).color(ACCENT));
                            } else {
                                ui.label(RichText::new("Off — music keeps playing when you take them off").size(12.0).color(WARN));
                            }
                        });
                        ui.add_space(10.0);
                        ui.label(RichText::new("How quickly it reacts").strong().size(13.5).color(TEXT));
                        ui.add_space(4.0);
                        if let Some(v) = chips(
                            ui,
                            busy == 0,
                            &[
                                ("Low", "low", wear_sens == 1),
                                ("Normal", "normal", wear_sens == 2),
                                ("High", "high", wear_sens == 3),
                            ],
                        ) {
                            self.send("wear-sensor", &[v.as_str()]);
                        }
                        if wear_sens == 1 {
                            wear_tip = "Needs a clear fit — fewest accidental pauses. Good for thick hair or glasses.";
                        } else if wear_sens == 2 {
                            wear_tip = "Balanced — the right choice for most people.";
                        } else if wear_sens == 3 {
                            wear_tip = "Very responsive — notices the lightest touch.";
                        } else {
                            wear_tip = "Change the level once to read the current sensitivity.";
                        }
                        ui.add_space(2.0);
                        ui.label(RichText::new(if ear_detection { wear_tip.to_string() } else { format!("{wear_tip} (Takes effect when wear detection is on.)") }).size(11.5).color(MUTED));
                        ui.add_space(4.0);
                        ui.label(RichText::new(format!("Headphones confirm: wear detection {} · {} sensitivity", if ear_detection { "on" } else { "off" }, sensitivity_label(wear_sens))).size(10.5).color(MUTED));
                    });

                    // Lower row in two columns.
                    ui.columns(2, |cols| {
                        card(&mut cols[0], Some(("STANDBY & BUTTON", VIOLET)), |ui| {
                            ui.label(RichText::new("Standby timer").size(12.5).color(MUTED));
                            ui.add_space(2.0);
                            if let Some(v) = chips(
                                ui,
                                busy == 0,
                                &[
                                    ("Never", "never", standby == 0),
                                    ("15 min", "15m", standby == 15),
                                    ("30 min", "30m", standby == 30),
                                    ("1 h", "1h", standby == 60),
                                    ("2 h", "2h", standby == 120),
                                ],
                            ) {
                                self.send("standby", &[v.as_str()]);
                            }
                            ui.add_space(10.0);
                            ui.label(RichText::new("Action button").size(12.5).color(MUTED));
                            ui.add_space(2.0);
                            if let Some(v) = chips(
                                ui,
                                busy == 0,
                                &[
                                    ("ANC / modes", "anc", action_button == "anc"),
                                    ("Voice assistant", "voice", action_button == "voice"),
                                ],
                            ) {
                                self.send("button", &[v.as_str()]);
                            }
                        });

                        card(&mut cols[1], Some(("MULTIPOINT & NAME", BLUE)), |ui| {
                            if wired {
                                ui.label(RichText::new("Multipoint is hidden while wired audio (USB-C / 3.5 mm) is active.").size(12.0).color(WARN));
                            } else {
                                ui.label(RichText::new("Devices paired to the headphone's multipoint slots.").size(12.0).color(MUTED));
                                ui.add_space(4.0);
                                if ui.add_enabled(busy == 0, egui::Button::new("List paired devices")).clicked() {
                                    self.send("multipoint", &["list"]);
                                }
                            }
                            ui.add_space(10.0);
                            ui.label(RichText::new("Name").size(12.5).color(MUTED));
                            ui.horizontal(|ui| {
                                if ui.add_enabled(busy == 0, egui::Button::new("Use model name")).clicked() {
                                    self.send("rename", &[if device_name.is_empty() { "Bowers & Wilkins headphone" } else { device_name.as_str() }]);
                                }
                                ui.label(RichText::new("alias only").size(11.0).color(MUTED));
                            });
                        });
                    });
                } else {
                    card(ui, Some(("APPLE AIRPODS", WARN)), |ui| {
                        ui.label(RichText::new("Audio-only session").strong().color(WARN));
                        ui.add_space(4.0);
                        ui.label(RichText::new("AirPods audio (A2DP), audio-path detection and the app's auto-pause coordinator are available. Battery, listening modes and other controls need the Apple Accessory Protocol (L2CAP PSM 0x1001), which stock Windows does not expose to user-mode programs. See docs/WINDOWS_PORT.md for the optional driver route.").size(12.5).color(MUTED));
                    });
                }

                ui.add_space(12.0);
                ui.label(RichText::new("Every change is confirmed by a read-back from the headphone before the dashboard updates.").size(11.0).color(MUTED));
            });
        });
    }
}

impl Gui {
    fn devices_card(&mut self, ui: &mut egui::Ui, devices: &[Value], scanning: bool, busy: u32) {
        if !self.show_devices {
            return;
        }
        card(ui, Some(("DEVICES", BLUE)), |ui| {
            if scanning || busy > 0 {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new("Scanning Bluetooth LE…").color(MUTED));
                });
            } else if devices.is_empty() {
                ui.label(RichText::new("No devices seen yet. Press “Scan for devices” while the headphone is awake.").size(12.5).color(MUTED));
            } else {
                for d in devices {
                    let raw_name = d["name"].as_str().unwrap_or("").to_string();
                    let shown = if raw_name.to_ascii_lowercase().contains("bwhp") {
                        "Bowers & Wilkins headphone".to_string()
                    } else if raw_name.is_empty() {
                        d["identifier"].as_str().unwrap_or("Unknown").to_string()
                    } else {
                        raw_name.clone()
                    };
                    let addr = d["address"].as_str().unwrap_or("").to_string();
                    let is_connected = d["connected"].as_bool().unwrap_or(false);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(shown).strong().color(TEXT));
                        if !addr.is_empty() {
                            ui.label(RichText::new(addr).color(MUTED).size(11.5));
                        }
                        if is_connected {
                            pill(ui, "connected", ACCENT);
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
        });
    }
}

/// A simple app icon: the accent ring on a dark rounded square.
fn app_icon() -> egui::IconData {
    const N: u32 = 64;
    let mut rgba = vec![0u8; (N * N * 4) as usize];
    let c = (N as f32 - 1.0) / 2.0;
    for y in 0..N {
        for x in 0..N {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let d = (dx * dx + dy * dy).sqrt();
            let i = ((y * N + x) * 4) as usize;
            let (r, g, b, a) = if d <= 26.0 {
                // dark disc
                (18u8, 22u8, 26u8, 255u8)
            } else {
                (0, 0, 0, 0)
            };
            let ring = if (15.0..=19.0).contains(&d) || d <= 5.0 { ACCENT } else { Color32::TRANSPARENT };
            let (r, g, b, a) = if ring.a() > 0 { (ring.r(), ring.g(), ring.b(), 255) } else { (r, g, b, a) };
            rgba[i] = r;
            rgba[i + 1] = g;
            rgba[i + 2] = b;
            rgba[i + 3] = a;
        }
    }
    egui::IconData { rgba, width: N, height: N }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Resonate for Windows")
            .with_icon(std::sync::Arc::new(app_icon()))
            .with_inner_size([880.0, 820.0])
            .with_min_inner_size([620.0, 540.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Resonate",
        options,
        Box::new(|cc| Ok(Box::new(Gui::new(cc)))),
    )
}
