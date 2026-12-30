//! Resonate GUI for Windows (egui/eframe).
//!
//! Fluent Design (Windows 11) styled dashboard that hosts the device manager
//! in-process: one exe, no daemon, no CLI. All controls go through
//! `DeviceManager::dispatch` and the UI only reflects read-back-confirmed state.
//!
//! Design language (reference: FluentWeather / WinUI 3): Segoe UI Variable,
//! Mica-like layered background, NavigationView rail, Fluent toggle switches,
//! InfoBar messages, 8 px rounded cards and the Windows accent palette.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use egui::{Align2, Color32, FontId, RichText, Stroke};
use resonate_win::feedback;
use resonate_win::ipc::Request;
use resonate_win::manager::DeviceManager;
use resonate_win::update;
use serde_json::Value;
use tokio::sync::mpsc;

// ---------------------------------------------------------------- Fluent tokens
const BG: Color32 = Color32::from_rgb(32, 32, 32); // Mica base (dark)
const SIDEBAR: Color32 = Color32::from_rgb(39, 39, 39);
const CARD: Color32 = Color32::from_rgb(44, 44, 44);
const CARD_HOVER: Color32 = Color32::from_rgb(53, 53, 53);
const INNER: Color32 = Color32::from_rgb(37, 37, 37);
const TEXT: Color32 = Color32::from_rgb(255, 255, 255);
const MUTED: Color32 = Color32::from_rgb(158, 158, 158);
const ACCENT: Color32 = Color32::from_rgb(96, 205, 255); // Windows accent (dark theme)
const ON_ACCENT: Color32 = Color32::from_rgb(0, 0, 0);
const SUCCESS: Color32 = Color32::from_rgb(108, 203, 95);
const WARN: Color32 = Color32::from_rgb(252, 225, 0);
const BAD: Color32 = Color32::from_rgb(255, 99, 71);
const VIOLET: Color32 = Color32::from_rgb(196, 181, 255);

fn stroke_color() -> Color32 {
    Color32::from_rgba_unmultiplied(255, 255, 255, 16)
}

fn selection_color() -> Color32 {
    Color32::from_rgba_unmultiplied(255, 255, 255, 18)
}

fn border() -> Stroke {
    Stroke::new(1.0_f32, stroke_color())
}

#[derive(Default)]
struct Shared {
    status: Option<Value>,
    last_message: String,
    last_message_at: Option<Instant>,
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
    /// Paired multipoint devices as last reported by the headphone.
    mp_devices: Vec<Value>,
    // Self-update: the latest release tag from GitHub, set when it is newer than us.
    latest_tag: Option<String>,
    downloads: Option<u64>,
    update_available: Option<String>,
    update_error: Option<String>,
    updating: bool,
}

enum UiCmd {
    Run { command: String, args: Vec<String>, quiet: bool },
    Devices,
    /// Live tone update. Sends only the bands that changed.
    SetTone { bass: Option<f32>, treble: Option<f32>, flat: bool },
    /// Check GitHub for a newer release.
    CheckUpdate,
    /// Download and install the newer release, then restart.
    Update,
}

const TONE_DEBOUNCE: Duration = Duration::from_millis(350);
const TONE_SETTLE: Duration = Duration::from_millis(1200);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    Sound,
    Device,
}

enum SidebarAction {
    CheckUpdate,
    Feedback,
}

struct Gui {
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::UnboundedSender<UiCmd>,
    page: Page,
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
    // Transient toast for unsolicited headphone events (e.g. a button press):
    // (text, shown at, hide at).
    event_seen: u64,
    toast: Option<(String, Instant, Instant)>,
    toasts_enabled: bool,
    toast_visible: bool,
    toast_pos: Option<egui::Pos2>,
    /// Device id awaiting a second click for "remove pairing".
    mp_confirm: Option<i64>,
    // Feedback dialog.
    show_feedback: bool,
    feedback_text: String,
    feedback_include_diag: bool,
    feedback_notice: Option<String>,
}

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_style(&cc.egui_ctx);
        // The app may have been relaunched by its own updater from a background
        // thread, which gets no foreground rights: ask for focus explicitly so the
        // window shows up instead of hiding behind other windows or minimized.
        cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);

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
                    // Host the device manager in-process: one exe, no daemon, no pipe.
                    let manager = DeviceManager::new();
                    worker_shared.lock().unwrap().daemon_ready = true;
                    ctx.request_repaint();

                    // Background tick loop: telemetry, audio path, link state.
                    {
                        let tick_mgr = manager.clone();
                        tokio::spawn(async move {
                            loop {
                                tokio::time::sleep(Duration::from_millis(1000)).await;
                                tick_mgr.tick().await;
                            }
                        });
                    }
                    // Fast event drain for button presses / wear notifications:
                    // independent of the telemetry tick so it stays snappy.
                    {
                        let drain_mgr = manager.clone();
                        let drain_ctx = ctx.clone();
                        tokio::spawn(async move {
                            loop {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                if drain_mgr.drain_events().await {
                                    // Wake the GUI even when its window is minimized or
                                    // occluded, so a toast is never stuck waiting for a
                                    // repaint that Windows would otherwise throttle.
                                    drain_ctx.request_repaint();
                                }
                            }
                        });
                    }

                    let spawn_cmd = |cmd: UiCmd, shared: Arc<Mutex<Shared>>, ctx: egui::Context| {
                        let shared = shared.clone();
                        let ctx = ctx.clone();
                        let manager = manager.clone();
                        tokio::spawn(async move {
                            match cmd {
                                UiCmd::Run { command, args, quiet } => {
                                    if !quiet {
                                        shared.lock().unwrap().busy += 1;
                                    }
                                    ctx.request_repaint();
                                    let is_multipoint = command == "multipoint";
                                    let is_disconnect = command == "disconnect";
                                    let resp = manager.dispatch(Request { id: 0, command, args }).await;
                                    {
                                        let mut s = shared.lock().unwrap();
                                        if is_multipoint && resp.ok && let Some(Value::Array(arr)) = &resp.data {
                                            s.mp_devices = arr.clone();
                                        }
                                        if is_disconnect && resp.ok {
                                            s.mp_devices.clear();
                                        }
                                        if !quiet {
                                            s.busy = s.busy.saturating_sub(1);
                                            s.last_ok = resp.ok;
                                            s.last_message = resp.message;
                                            s.last_message_at = Some(Instant::now());
                                        } else {
                                            // Background auto-connect: keep its outcome out of the
                                            // user-facing message bar.
                                            s.quiet_in_flight = false;
                                            s.auto_connect_error = if resp.ok { None } else { Some(resp.message) };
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
                                    let resp = manager.dispatch(Request { id: 0, command: "eq".into(), args }).await;
                                    {
                                        let mut s = shared.lock().unwrap();
                                        s.tone_in_flight = false;
                                        s.tone_hold_until = Some(Instant::now() + TONE_SETTLE);
                                        s.last_ok = resp.ok;
                                        s.last_message = resp.message;
                                        s.last_message_at = Some(Instant::now());
                                        if !resp.ok {
                                            s.tone_failures = s.tone_failures.wrapping_add(1);
                                        }
                                    }
                                    ctx.request_repaint();
                                }
                                UiCmd::Devices => {
                                    shared.lock().unwrap().scanning = true;
                                    ctx.request_repaint();
                                    let resp = manager.dispatch(Request { id: 0, command: "devices".into(), args: Vec::new() }).await;
                                    {
                                        let mut s = shared.lock().unwrap();
                                        s.scanning = false;
                                        if resp.ok {
                                            if let Some(Value::Array(arr)) = resp.data {
                                                s.devices = arr;
                                            }
                                        }
                                        s.last_ok = resp.ok;
                                        s.last_message = resp.message;
                                        s.last_message_at = Some(Instant::now());
                                    }
                                    ctx.request_repaint();
                                }
                                UiCmd::CheckUpdate => {
                                    let demo = std::env::var_os("RESONATE_GUI_DEMO").is_some();
                                    let result = if demo {
                                        Ok(update::ReleaseInfo { tag: "v9.9.9".into(), exe_url: None, page_url: String::new(), downloads: Some(1234) })
                                    } else {
                                        tokio::task::spawn_blocking(update::fetch_latest)
                                            .await
                                            .unwrap_or_else(|e| Err(e.to_string()))
                                    };
                                    let mut s = shared.lock().unwrap();
                                    match result {
                                        Ok(info) => {
                                            s.update_error = None;
                                            s.update_available = update::is_newer(&info.tag, update::current_version())
                                                .then(|| info.tag.clone());
                                            s.downloads = info.downloads;
                                            s.latest_tag = Some(info.tag);
                                        }
                                        Err(e) => s.update_error = Some(e),
                                    }
                                    drop(s);
                                    ctx.request_repaint();
                                }
                                UiCmd::Update => {
                                    shared.lock().unwrap().updating = true;
                                    ctx.request_repaint();
                                    let result = tokio::task::spawn_blocking(update::download_and_install)
                                        .await
                                        .unwrap_or_else(|e| Err(e.to_string()));
                                    match result {
                                        Ok(()) => {
                                            // Relaunch the freshly installed exe, give it time to
                                            // come up, then quit this instance. If the relaunch
                                            // fails, stay alive and say so.
                                            let spawned = std::env::current_exe()
                                                .map_err(|e| e.to_string())
                                                .and_then(|exe| {
                                                    std::process::Command::new(exe)
                                                        .spawn()
                                                        .map(|_| ())
                                                        .map_err(|e| e.to_string())
                                                });
                                            match spawned {
                                                Ok(()) => {
                                                    tokio::time::sleep(Duration::from_millis(900)).await;
                                                    std::process::exit(0);
                                                }
                                                Err(e) => {
                                                    let mut s = shared.lock().unwrap();
                                                    s.updating = false;
                                                    s.update_error = Some(format!(
                                                        "Update installed, but Resonate could not restart itself ({e}). Close this window and open Resonate again."
                                                    ));
                                                    drop(s);
                                                    ctx.request_repaint();
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            let mut s = shared.lock().unwrap();
                                            s.updating = false;
                                            s.update_error = Some(e);
                                            drop(s);
                                            ctx.request_repaint();
                                        }
                                    }
                                }
                            }
                        });
                    };

                    // Check for a newer release once at startup.
                    spawn_cmd(UiCmd::CheckUpdate, worker_shared.clone(), ctx.clone());

                    let mut tick = tokio::time::interval(Duration::from_millis(250));
                    let mut next_auto_connect = tokio::time::Instant::now();

                    loop {
                        tokio::select! {
                            maybe = rx.recv() => {
                                match maybe {
                                    Some(cmd) => spawn_cmd(cmd, worker_shared.clone(), ctx.clone()),
                                    None => break,
                                }
                            }
                            _ = tick.tick() => {
                                let resp = manager.dispatch(Request { id: 0, command: "status".into(), args: Vec::new() }).await;
                                if let Some(data) = resp.data {
                                    let connected = data["connected"].as_bool().unwrap_or(false);
                                    {
                                        let mut s = worker_shared.lock().unwrap();
                                        s.status = Some(data);
                                    }
                                    ctx.request_repaint();
                                    // Auto-connect on launch and auto-reconnect if the headphone restarts.
                                    if connected {
                                        next_auto_connect = tokio::time::Instant::now() + Duration::from_secs(2);
                                    } else if tokio::time::Instant::now() >= next_auto_connect {
                                        let (in_flight, radio_down) = {
                                            let s = worker_shared.lock().unwrap();
                                            (
                                                s.quiet_in_flight,
                                                s.auto_connect_error.as_deref().is_some_and(|e| {
                                                    e.contains("Bluetooth radio unavailable") || e.contains("no Bluetooth adapter")
                                                }),
                                            )
                                        };
                                        if !in_flight {
                                            // Back off harder when there is no radio at all: retrying cannot help.
                                            next_auto_connect = tokio::time::Instant::now()
                                                + Duration::from_secs(if radio_down { 60 } else { 8 });
                                            worker_shared.lock().unwrap().quiet_in_flight = true;
                                            spawn_cmd(UiCmd::Run { command: "connect".into(), args: Vec::new(), quiet: true }, worker_shared.clone(), ctx.clone());
                                        }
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
            page: match std::env::var("RESONATE_GUI_PAGE").as_deref() {
                Ok("sound") => Page::Sound,
                Ok("device") => Page::Device,
                _ => Page::Home,
            },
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
            event_seen: 0,
            toast: None,
            toasts_enabled: true,
            toast_visible: false,
            toast_pos: None,
            mp_confirm: None,
            show_feedback: false,
            feedback_text: String::new(),
            feedback_include_diag: true,
            feedback_notice: None,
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

fn load_fonts(ctx: &egui::Context) {
    // Prefer the Windows 11 variable font, then classic Segoe UI.
    let candidates = [
        r"C:\Windows\Fonts\SegUIVar.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\SegoeUI.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert("segoe".into(), Arc::new(egui::FontData::from_owned(bytes)));
            if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                family.insert(0, "segoe".into());
            }
            ctx.set_fonts(fonts);
            return;
        }
    }
}

fn apply_style(ctx: &egui::Context) {
    load_fonts(ctx);

    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = CARD;
    visuals.extreme_bg_color = INNER;
    visuals.faint_bg_color = CARD;
    visuals.hyperlink_color = ACCENT;
    visuals.selection.bg_fill = ACCENT.gamma_multiply(0.35);
    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = border();
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(58, 58, 58);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(58, 58, 58);
    visuals.widgets.inactive.bg_stroke = border();
    visuals.widgets.hovered.bg_fill = CARD_HOVER;
    visuals.widgets.hovered.weak_bg_fill = CARD_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 40));
    visuals.widgets.active.bg_fill = ACCENT.gamma_multiply(0.5);
    visuals.widgets.active.weak_bg_fill = ACCENT.gamma_multiply(0.5);

    let mut style = (*ctx.style()).clone();
    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(14.0, 6.0);
    style.spacing.slider_width = 240.0;
    style.spacing.interact_size.y = 30.0;
    style.text_styles = [
        (egui::TextStyle::Heading, FontId::new(24.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Body, FontId::new(14.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Button, FontId::new(14.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Small, FontId::new(12.0, egui::FontFamily::Proportional)),
        (egui::TextStyle::Monospace, FontId::new(13.0, egui::FontFamily::Monospace)),
    ]
    .into();
    ctx.set_style(style);
}

/// Fluent card: 8 px radius, 1 px translucent stroke, generous padding.
fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(CARD)
        .stroke(border())
        .corner_radius(8.0_f32)
        .inner_margin(egui::Margin::same(16))
        .outer_margin(egui::Margin::symmetric(0, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn section(ui: &mut egui::Ui, title: &str, subtitle: Option<&str>) {
    ui.add_space(6.0);
    ui.label(RichText::new(title).size(15.0).color(TEXT));
    if let Some(s) = subtitle {
        ui.label(RichText::new(s).size(12.0).color(MUTED));
    }
    ui.add_space(6.0);
}

fn dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(radius * 2.0 + 2.0, radius * 2.0 + 2.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

fn logo(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let c = rect.center();
    let p = ui.painter();
    p.circle_stroke(c, size * 0.42, Stroke::new(size * 0.075, ACCENT));
    p.circle_stroke(c, size * 0.23, Stroke::new(size * 0.075, ACCENT.gamma_multiply(0.55)));
    p.circle_filled(c, size * 0.07, ACCENT);
}

fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.18))
        .stroke(Stroke::new(1.0_f32, color.gamma_multiply(0.5)))
        .corner_radius(999.0_f32)
        .inner_margin(egui::Margin::symmetric(10, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).size(12.0));
        });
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

/// Fluent NavigationView item. Returns true when clicked.
fn nav_item(ui: &mut egui::Ui, label: &str, selected: bool) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 38.0), egui::Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect.shrink2(egui::vec2(0.0, 1.0)), 6.0, selection_color());
        let bar = egui::Rect::from_min_size(rect.left_center() + egui::vec2(5.0, -8.0), egui::vec2(3.0, 16.0));
        p.rect_filled(bar, 2.0, ACCENT);
    } else if resp.hovered() {
        p.rect_filled(rect.shrink2(egui::vec2(0.0, 1.0)), 6.0, Color32::from_rgba_unmultiplied(255, 255, 255, 10));
    }
    p.text(
        rect.left_center() + egui::vec2(18.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::new(14.0, egui::FontFamily::Proportional),
        if selected { TEXT } else { MUTED },
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// Fluent toggle switch. Returns a new value when clicked.
fn toggle(ui: &mut egui::Ui, on: bool) -> Option<bool> {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(44.0, 22.0), egui::Sense::click());
    let t = rect.shrink(2.0);
    let track = if on { ACCENT } else { Color32::from_rgba_unmultiplied(255, 255, 255, 30) };
    ui.painter().rect_filled(t, t.height() / 2.0, track);
    let knob_x = if on { t.right() - t.height() / 2.0 } else { t.left() + t.height() / 2.0 };
    ui.painter()
        .circle_filled(egui::pos2(knob_x, t.center().y), t.height() / 2.0 - 4.0, if on { ON_ACCENT } else { MUTED });
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if resp.clicked() { Some(!on) } else { None }
}

/// Fluent "SelectorBar"-style segmented control. `options` are (label, value, selected).
fn segmented(ui: &mut egui::Ui, enabled: bool, options: &[(&str, &str, bool)]) -> Option<String> {
    let mut clicked = None;
    egui::Frame::new()
        .fill(INNER)
        .corner_radius(8.0_f32)
        .inner_margin(egui::Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                for (label, value, selected) in options {
                    let text = RichText::new(*label).size(13.0);
                    let btn = if *selected {
                        egui::Button::new(text.color(ON_ACCENT)).fill(ACCENT).corner_radius(5.0_f32)
                    } else {
                        egui::Button::new(text.color(TEXT)).fill(Color32::TRANSPARENT).corner_radius(5.0_f32)
                    };
                    if ui.add_enabled(enabled, btn.min_size(egui::vec2(0.0, 28.0))).clicked() && !*selected {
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
            let text = RichText::new(*label).size(12.5);
            let btn = if *selected {
                egui::Button::new(text.color(ON_ACCENT)).fill(ACCENT).corner_radius(5.0_f32)
            } else {
                egui::Button::new(text.color(TEXT))
                    .fill(Color32::from_rgb(58, 58, 58))
                    .corner_radius(5.0_f32)
            };
            if ui.add_enabled(enabled, btn.min_size(egui::vec2(0.0, 26.0))).clicked() && !*selected {
                clicked = Some((*value).to_string());
            }
        }
    });
    clicked
}

/// Battery as a Fluent progress ring with the percentage in the middle.
fn battery_ring(ui: &mut egui::Ui, percent: i64, charging: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(100.0, 100.0), egui::Sense::hover());
    let center = rect.center();
    let radius = 40.0;
    let painter = ui.painter();
    painter.circle_stroke(center, radius, Stroke::new(6.0_f32, Color32::from_rgb(58, 58, 58)));

    let frac = (percent.clamp(0, 100) as f32) / 100.0;
    let color = if charging {
        ACCENT
    } else if percent <= 20 {
        BAD
    } else if percent <= 50 {
        WARN
    } else {
        SUCCESS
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
        painter.add(egui::Shape::line(pts, Stroke::new(6.0_f32, color)));
    }
    painter.text(
        center - egui::vec2(0.0, 7.0),
        Align2::CENTER_CENTER,
        format!("{percent}%"),
        FontId::new(21.0, egui::FontFamily::Proportional),
        TEXT,
    );
    painter.text(
        center + egui::vec2(0.0, 14.0),
        Align2::CENTER_CENTER,
        if charging { "charging" } else { "battery" },
        FontId::new(10.5, egui::FontFamily::Proportional),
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
        "bwFirmware": "2.1.5",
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
        "eventText": "Listening mode: Transparency",
        "eventSeq": 1,
    }))
}

/// Collapses a message to a single short line for the InfoBar.
fn one_line(s: &str) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 220 {
        collapsed.chars().take(217).collect::<String>() + "…"
    } else {
        collapsed
    }
}

fn mode_label(mode: &str) -> &'static str {
    match mode {
        "anc" | "noise_cancellation" => "Noise cancellation",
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

// ---------------------------------------------------------------- app

impl eframe::App for Gui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(250));

        let (status, busy, last_message, last_message_at, last_ok, devices, scanning, tone_in_flight, tone_hold_until, tone_failures, auto_connect_error, update_available, updating, update_error, latest_tag, downloads, mp_devices) = {
            let s = self.shared.lock().unwrap();
            (
                s.status.clone(),
                s.busy,
                s.last_message.clone(),
                s.last_message_at,
                s.last_ok,
                s.devices.clone(),
                s.scanning,
                s.tone_in_flight,
                s.tone_hold_until,
                s.tone_failures,
                s.auto_connect_error.clone(),
                s.update_available.clone(),
                s.updating,
                s.update_error.clone(),
                s.latest_tag.clone(),
                s.downloads,
                s.mp_devices.clone(),
            )
        };
        // Messages are transient: one line, truncated, and they expire so nothing
        // can get stuck on screen.
        let last_message = if last_message_at.map(|t| t.elapsed() < Duration::from_secs(12)).unwrap_or(false) {
            one_line(&last_message)
        } else {
            String::new()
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
        let model_name = status["modelName"].as_str().unwrap_or("").to_string();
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

        // Unsolicited headphone events (button presses) arrive as a bumped sequence.
        let event_seq = status["eventSeq"].as_u64().unwrap_or(0);
        if event_seq != self.event_seen {
            self.event_seen = event_seq;
            let text = status["eventText"].as_str().unwrap_or("").to_string();
            if self.toasts_enabled && !text.is_empty() {
                // Longer in demo mode so a screenshot can catch it.
                let secs = if std::env::var_os("RESONATE_GUI_DEMO").is_some() { 8.0 } else { 1.5 };
                let start = Instant::now();
                // Replaces any toast already on screen and restarts its timer.
                self.toast = Some((text, start, start + Duration::from_secs_f32(secs)));
            }
        }

        let now = Instant::now();
        let tone_hold_active = tone_in_flight || tone_hold_until.map(|t| now < t).unwrap_or(false);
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
                let hold = self.eq5_hold_until.map(|t| now < t).unwrap_or(false);
                if !self.eq5_synced || (!self.eq5_dirty && !tone_in_flight && busy == 0 && !hold) {
                    self.sync_eq5(&status);
                }
            }
            if !self.tone_synced {
                self.sync_tone(&status);
            }
            if tone_failures != self.tone_last_failure_seen {
                self.tone_last_failure_seen = tone_failures;
                self.tone_dirty = false;
                self.tone_last_edit = None;
                self.sync_tone(&status);
            } else if !self.tone_dirty && !tone_hold_active {
                if let Some(b) = confirmed_bass {
                    self.bass_db = b;
                }
                if let Some(t) = confirmed_treble {
                    self.treble_db = t;
                }
                self.tone_assumed = None;
            }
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

        // ------------------------------------------------------------ nav rail
        egui::SidePanel::left("nav")
            .exact_width(214.0)
            .resizable(false)
            .frame(egui::Frame::new().fill(SIDEBAR).inner_margin(egui::Margin::symmetric(12, 16)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    logo(ui, 26.0);
                    ui.label(RichText::new("Resonate").size(17.0).color(TEXT));
                });
                ui.add_space(18.0);
                if nav_item(ui, "Home", self.page == Page::Home) {
                    self.page = Page::Home;
                }
                if nav_item(ui, "Sound", self.page == Page::Sound) {
                    self.page = Page::Sound;
                }
                if nav_item(ui, "Device", self.page == Page::Device) {
                    self.page = Page::Device;
                }
                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Notifications").size(12.0).color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(on) = toggle(ui, self.toasts_enabled) {
                            self.toasts_enabled = on;
                        }
                    });
                })
                .response
                .on_hover_text("Show a popup when the headphone reports a change (e.g. its noise button).");
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(4.0);
                    if let Some(action) = sidebar_status(ui, &status, connected, busy, tone_in_flight, &audio_path, latest_tag.as_deref(), downloads, update_error.as_deref()) {
                        match action {
                            SidebarAction::CheckUpdate => {
                                let _ = self.tx.send(UiCmd::CheckUpdate);
                            }
                            SidebarAction::Feedback => {
                                self.show_feedback = true;
                                self.feedback_notice = None;
                            }
                        }
                    }
                });
            });

        // ------------------------------------------------------------ info bar
        egui::TopBottomPanel::bottom("infobar")
            .frame(egui::Frame::new().fill(BG).inner_margin(egui::Margin::symmetric(20, 10)))
            .show(ctx, |ui| {
                if last_message.is_empty() {
                    ui.label(RichText::new("Ready.").color(MUTED).size(12.0));
                } else {
                    let color = if last_ok { SUCCESS } else { BAD };
                    egui::Frame::new()
                        .fill(CARD)
                        .stroke(border())
                        .corner_radius(6.0_f32)
                        .inner_margin(egui::Margin::symmetric(12, 7))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(if last_ok { "i" } else { "!" }).strong().color(color));
                                ui.label(RichText::new(last_message.clone()).color(TEXT).size(12.0));
                            });
                        });
                }
            });

        // ------------------------------------------------------------ content
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.add_space(6.0);

                // Update banner: shown on every page when GitHub has a newer release.
                if let Some(tag) = &update_available {
                    egui::Frame::new()
                        .fill(ACCENT.gamma_multiply(0.10))
                        .stroke(Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.35)))
                        .corner_radius(8.0_f32)
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .outer_margin(egui::Margin::symmetric(0, 4))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("Update available · {tag}")).size(13.0).color(TEXT));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if updating {
                                        ui.spinner();
                                        ui.label(RichText::new("Installing…").size(12.0).color(MUTED));
                                    } else {
                                        let btn = egui::Button::new(RichText::new("Download & install").color(ON_ACCENT))
                                            .fill(ACCENT)
                                            .corner_radius(5.0_f32);
                                        if ui.add(btn).clicked() {
                                            let _ = self.tx.send(UiCmd::Update);
                                        }
                                    }
                                });
                            });
                            if let Some(err) = &update_error {
                                ui.label(RichText::new(err).size(11.0).color(BAD));
                            }
                        });
                    ui.add_space(2.0);
                }

                match self.page {
                    Page::Home => {
                        self.page_header(ui, "Home", "Your headphone at a glance");
                        if !connected {
                            self.welcome(ui, &status, busy, &auto_connect_error, &devices, scanning, &last_message);
                        } else {
                            self.home(ui, &status, connected, is_bw, is_five_band, &device_name, &model_name, &audio_path, wired, battery, charging, noise_mode.clone(), ear_detection, busy, tone_in_flight, &audio_detail, &eq_preset, &devices, scanning);
                        }
                    }
                    Page::Sound => {
                        self.page_header(ui, "Sound", "Listening mode and equalizer");
                        if !connected {
                            self.disconnected_hint(ui, busy);
                        } else if is_bw {
                            self.sound(ui, &noise_mode, is_five_band, busy, tone_in_flight, &eq_preset, &device_name, now);
                        } else {
                            self.apple_note(ui, &status);
                        }
                    }
                    Page::Device => {
                        self.page_header(ui, "Device", "Comfort, buttons and connection details");
                        if !connected {
                            self.disconnected_hint(ui, busy);
                        } else if is_bw {
                            self.device(ui, &status, ear_detection, wear_sens, standby, action_button.clone(), wired, busy, &device_name, &audio_path, &audio_detail, &bw_class, &model_name, &last_message, &mp_devices);
                        } else {
                            self.apple_note(ui, &status);
                        }
                    }
                }
                ui.add_space(10.0);
            });
        });

        // ------------------------------------------------------------ feedback dialog
        self.feedback_window(ctx, &status, &last_message);

        // ------------------------------------------------------------ toast
        // A tiny always-on-top, click-through overlay window, so the notification
        // is visible in whatever app the user is in (driven by unsolicited
        // headphone events: noise-control button, wear sensor...).
        //
        // The window is created once, hidden, and only shown while a toast is
        // active: creating it per notification caused a white flash and a pop on
        // the wrong monitor before its position was applied.
        if !self.toasts_enabled {
            self.toast = None;
        }
        if let Some((_, _, until)) = &self.toast {
            if Instant::now() >= *until {
                self.toast = None;
            }
        }
        let toast_id = egui::ViewportId::from_hash_of("resonate-toast");
        let monitor = ctx
            .input(|i| i.viewport().monitor_size)
            .unwrap_or(egui::vec2(1920.0, 1080.0));
        let outer = ctx.input(|i| i.viewport().outer_rect);
        // Prefer the main window's monitor (correct on multi-monitor setups);
        // fall back to the primary monitor when the window is minimized.
        let pos = if let Some(r) = outer.filter(|r| r.width() > 200.0 && r.left() > -10_000.0) {
            egui::pos2(r.right() - 282.0, r.bottom() - 112.0)
        } else {
            egui::pos2((monitor.x - 282.0).max(0.0), (monitor.y - 112.0).max(0.0))
        };
        let (text, alpha) = match &self.toast {
            Some((text, _, until)) => {
                let remaining = until.saturating_duration_since(Instant::now()).as_secs_f32();
                // Fade out only: the first painted frame is already complete.
                (text.clone(), (remaining / 0.35).clamp(0.0, 1.0))
            }
            None => (String::new(), 0.0),
        };
        let active = self.toast.is_some();
        let pos_changed = self.toast_pos != Some(pos);
        if active {
            // Sent every frame: on the very first frame the viewport does not
            // exist yet, so a one-shot command would be lost. Idempotent otherwise.
            ctx.send_viewport_cmd_to(toast_id, egui::ViewportCommand::InnerSize(egui::vec2(260.0, 56.0)));
            if pos_changed {
                ctx.send_viewport_cmd_to(toast_id, egui::ViewportCommand::OuterPosition(pos));
                self.toast_pos = Some(pos);
            }
            // New text replaces the old toast and the fade needs fresh frames.
            ctx.request_repaint_of(toast_id);
        } else if self.toast_visible {
            // Back to an invisible 1x1 px window.
            ctx.send_viewport_cmd_to(toast_id, egui::ViewportCommand::InnerSize(egui::vec2(1.0, 1.0)));
        }
        self.toast_visible = active;
        let viewport = egui::ViewportBuilder::default()
            .with_decorations(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_active(false)
            .with_mouse_passthrough(true)
            .with_inner_size([1.0, 1.0])
            .with_position(pos);
        ctx.show_viewport_deferred(toast_id, viewport, move |ctx, _class| {
            if alpha <= 0.0 {
                return;
            }
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(CARD).inner_margin(egui::Margin::ZERO))
                .show(ctx, |ui| {
                    let rect = ui.max_rect();
                    let bar = egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height()));
                    ui.painter().rect_filled(bar, 0.0, ACCENT.gamma_multiply(alpha));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        dot(ui, ACCENT.gamma_multiply(alpha), 4.0);
                        ui.add_space(1.0);
                        ui.vertical(|ui| {
                            let (title, value) = text
                                .split_once(": ")
                                .unwrap_or(("Headphone", text.as_str()));
                            ui.label(RichText::new(title).size(10.0).color(MUTED.gamma_multiply(alpha)));
                            ui.label(RichText::new(value).size(14.0).strong().color(TEXT.gamma_multiply(alpha)));
                        });
                    });
                });
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn sidebar_status(ui: &mut egui::Ui, status: &Value, connected: bool, busy: u32, tone_in_flight: bool, audio_path: &str, latest: Option<&str>, downloads: Option<u64>, update_error: Option<&str>) -> Option<SidebarAction> {
    let mut action = None;
    egui::Frame::new()
        .fill(CARD)
        .corner_radius(8.0_f32)
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            // The sidebar uses a bottom-up layout; force normal top-down order inside the card.
            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
            ui.horizontal(|ui| {
                if busy > 0 || tone_in_flight {
                    ui.spinner();
                    ui.label(RichText::new("Working…").size(12.5).color(WARN));
                } else if connected {
                    pulse_dot(ui, SUCCESS);
                    ui.label(RichText::new("Connected").size(12.5).color(TEXT));
                } else {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 4.0, MUTED);
                    ui.label(RichText::new("Not connected").size(12.5).color(MUTED));
                }
            });
            if connected {
                let model = status["modelName"].as_str().unwrap_or("");
                if !model.is_empty() {
                    ui.label(RichText::new(model).size(11.5).color(MUTED));
                }
                if let Some(b) = status["batteryPercent"].as_i64() {
                    if b >= 0 {
                        ui.add_space(5.0);
                        battery_bar(ui, b, status["isCharging"].as_bool().unwrap_or(false));
                        ui.label(RichText::new(format!("{b}% · {}", path_label(audio_path))).size(11.0).color(MUTED));
                    }
                }
            } else {
                ui.label(RichText::new("Bluetooth LE control").size(11.0).color(MUTED));
            }
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("v{}", update::current_version())).size(10.5).color(MUTED));
                if let Some(tag) = latest {
                    ui.label(RichText::new(format!("· latest {tag}")).size(10.5).color(MUTED));
                }
            });
            if let Some(n) = downloads {
                ui.label(RichText::new(format!("{n} total downloads")).size(10.5).color(MUTED));
            }
            ui.add_space(2.0);
            let btn = egui::Button::new(RichText::new("Check for updates").size(10.5))
                .fill(Color32::TRANSPARENT)
                .min_size(egui::vec2(ui.available_width(), 0.0));
            if ui.add(btn).clicked() {
                action = Some(SidebarAction::CheckUpdate);
            }
            let feedback_btn = egui::Button::new(RichText::new("Send feedback").size(10.5))
                .fill(Color32::TRANSPARENT)
                .min_size(egui::vec2(ui.available_width(), 0.0));
            if ui.add(feedback_btn).on_hover_text("Open a GitHub issue with your headphone details and app version filled in. Nothing is sent until you press Submit on GitHub.").clicked() {
                action = Some(SidebarAction::Feedback);
            }
            if let Some(err) = update_error {
                ui.label(RichText::new(one_line(err)).size(10.0).color(BAD));
            }
            });
        });
    action
}

fn battery_bar(ui: &mut egui::Ui, percent: i64, charging: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 5.0), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, 2.5, Color32::from_rgb(58, 58, 58));
    let w = rect.width() * (percent.clamp(0, 100) as f32 / 100.0);
    let fill = egui::Rect::from_min_size(rect.min, egui::vec2(w, rect.height()));
    let color = if charging {
        ACCENT
    } else if percent <= 20 {
        BAD
    } else {
        SUCCESS
    };
    p.rect_filled(fill, 2.5, color);
}

impl Gui {
    fn feedback_window(&mut self, ctx: &egui::Context, status: &Value, last_message: &str) {
        if !self.show_feedback {
            return;
        }
        let mut open = true;
        egui::Window::new("Send feedback")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .default_width(500.0)
            .show(ctx, |ui| {
                ui.set_width(500.0);
                ui.label(RichText::new("Tell us what worked or what didn't. “Open GitHub issue” opens a new issue in your browser with your text and diagnostics already filled in — nothing is sent until you press Submit there.").size(12.0).color(MUTED));
                ui.add_space(8.0);
                ui.add(
                    egui::TextEdit::multiline(&mut self.feedback_text)
                        .desired_rows(6)
                        .desired_width(f32::INFINITY)
                        .hint_text("e.g. Px7 S3: ANC, 5-band EQ and multipoint all worked. Firmware 2.1.5."),
                );
                ui.add_space(6.0);
                ui.checkbox(
                    &mut self.feedback_include_diag,
                    "Include diagnostics (app version, Windows, headphone model, connection details)",
                );
                let diag = feedback::format_diagnostics(status, last_message);
                if self.feedback_include_diag {
                    egui::CollapsingHeader::new("Preview diagnostics").show(ui, |ui| {
                        ui.label(RichText::new(diag.clone()).size(10.5).color(MUTED).monospace());
                    });
                }
                ui.add_space(8.0);
                let body = feedback::issue_body(&self.feedback_text, if self.feedback_include_diag { &diag } else { "" });
                let title = feedback::issue_title(status);
                let mut close = false;
                ui.horizontal(|ui| {
                    let open_btn = egui::Button::new(RichText::new("Open GitHub issue").color(ON_ACCENT))
                        .fill(ACCENT)
                        .corner_radius(5.0_f32);
                    if ui.add(open_btn).on_hover_text("Opens a new issue on GitHub in your browser. You can edit it before submitting.").clicked() {
                        let url = feedback::issue_url(&title, &body);
                        match feedback::open_url(&url) {
                            Ok(()) => self.feedback_notice = Some("Opened GitHub in your browser — review and press Submit there.".to_string()),
                            Err(e) => self.feedback_notice = Some(format!("Could not open your browser ({e}). Use “Copy issue text” and paste it into an issue manually.")),
                        }
                    }
                    if ui.button("Copy issue text").on_hover_text("Copies your text plus diagnostics to the clipboard.").clicked() {
                        ui.ctx().copy_text(format!("{title}\n\n{body}"));
                        self.feedback_notice = Some("Copied the issue title, text and diagnostics to your clipboard.".to_string());
                    }
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                });
                if let Some(notice) = &self.feedback_notice {
                    ui.add_space(4.0);
                    ui.label(RichText::new(notice).size(11.0).color(MUTED));
                }
                if close {
                    self.show_feedback = false;
                }
            });
        if !open {
            self.show_feedback = false;
        }
    }

    fn page_header(&self, ui: &mut egui::Ui, title: &str, subtitle: &str) {
        ui.label(RichText::new(title).size(26.0).color(TEXT));
        ui.label(RichText::new(subtitle).size(12.5).color(MUTED));
        ui.add_space(8.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
        ui.painter().rect_filled(rect, 0.0, stroke_color());
        ui.add_space(6.0);
    }

    fn disconnected_hint(&mut self, ui: &mut egui::Ui, busy: u32) {
        card(ui, |ui| {
            ui.label(RichText::new("No headphone connected").size(16.0).color(TEXT));
            ui.label(RichText::new("Go to Home and press Connect headphone to start a session.").size(12.5).color(MUTED));
            ui.add_space(8.0);
            if ui.add_enabled(busy == 0, egui::Button::new("Connect headphone")).clicked() {
                self.send("connect", &[]);
            }
        });
    }

    fn apple_note(&mut self, ui: &mut egui::Ui, status: &Value) {
        card(ui, |ui| {
            ui.label(RichText::new("Audio-only session").strong().color(WARN));
            ui.add_space(4.0);
            ui.label(RichText::new("AirPods audio (A2DP), audio-path detection and the auto-pause coordinator are available. Battery and in-ear state come from the AirPods' BLE beacon. Listening modes and other controls need the Apple Accessory Protocol (L2CAP PSM 0x1001), which stock Windows does not expose to user-mode programs; see docs/WINDOWS_PORT.md for the optional driver route.").size(12.5).color(MUTED));
            let left = status["batteryLeft"].as_i64();
            let right = status["batteryRight"].as_i64();
            let case = status["batteryCase"].as_i64();
            if left.is_some() || right.is_some() || case.is_some() {
                let charging = status["isCharging"].as_bool().unwrap_or(false);
                let pct = |v: Option<i64>| match v {
                    Some(p) => format!("{p}%"),
                    None => "unknown".to_string(),
                };
                ui.add_space(6.0);
                ui.label(RichText::new(format!("Battery: left {} · right {} · case {}{}", pct(left), pct(right), pct(case), if charging { " · charging" } else { "" })).size(12.0).color(TEXT));
            }
        });
    }

    // ------------------------------------------------------------ Home
    fn welcome(&mut self, ui: &mut egui::Ui, status: &Value, busy: u32, auto_connect_error: &Option<String>, devices: &[Value], scanning: bool, last_message: &str) {
        egui::Frame::new()
            .fill(CARD)
            .stroke(border())
            .corner_radius(8.0_f32)
            .inner_margin(egui::Margin::same(24))
            .outer_margin(egui::Margin::symmetric(0, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(64.0, 64.0), egui::Sense::hover());
                    let c = rect.center();
                    let p = ui.painter();
                    p.circle_filled(c, 30.0, ACCENT.gamma_multiply(0.07));
                    p.circle_filled(c, 22.0, ACCENT.gamma_multiply(0.09));
                    p.circle_stroke(c, 28.0, Stroke::new(3.0_f32, ACCENT));
                    p.circle_stroke(c, 16.0, Stroke::new(3.0_f32, ACCENT.gamma_multiply(0.5)));
                    p.circle_filled(c, 5.0, ACCENT);
                    ui.add_space(8.0);
                    ui.label(RichText::new("Let's get you listening").size(24.0).color(TEXT));
                    ui.label(RichText::new("Resonate controls Bowers & Wilkins headphones over Bluetooth LE and shows AirPods for audio.").size(12.5).color(MUTED));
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
                            .fill(INNER)
                            .corner_radius(6.0_f32)
                            .inner_margin(egui::Margin::same(12))
                            .outer_margin(egui::Margin::symmetric(0, 3))
                            .show(col, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    egui::Frame::new()
                                        .fill(ACCENT.gamma_multiply(0.15))
                                        .corner_radius(999.0_f32)
                                        .inner_margin(egui::Margin::symmetric(8, 2))
                                        .show(ui, |ui| {
                                            ui.label(RichText::new(*n).color(ACCENT).size(12.0));
                                        });
                                    ui.label(RichText::new(*title).size(14.0).color(TEXT));
                                });
                                ui.label(RichText::new(*text).size(12.0).color(MUTED));
                            });
                    }
                });
                ui.add_space(14.0);
                ui.horizontal_wrapped(|ui| {
                    let btn = egui::Button::new(RichText::new("Connect headphone").color(ON_ACCENT))
                        .fill(ACCENT)
                        .corner_radius(5.0_f32)
                        .min_size(egui::vec2(0.0, 34.0));
                    if ui.add_enabled(busy == 0, btn).on_hover_text("Opens the control connection to your headphone. It finds the headphone automatically.").clicked() {
                        self.send("connect", &[]);
                    }
                    let scan = egui::Button::new(RichText::new("Scan for devices").color(TEXT))
                        .fill(Color32::from_rgb(58, 58, 58))
                        .corner_radius(5.0_f32)
                        .min_size(egui::vec2(0.0, 34.0));
                    if ui.add_enabled(busy == 0, scan).on_hover_text("Only lists nearby Bluetooth devices. Nothing is connected until you press Connect.").clicked() {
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
                ui.add_space(6.0);
                ui.label(RichText::new("Connect attaches to your headphone · Scan only lists what is nearby.").size(11.0).color(MUTED));
                if let Some(err) = auto_connect_error {
                    ui.add_space(8.0);
                    ui.label(RichText::new(format!("Automatic reconnect: {err}")).size(11.5).color(WARN));
                }
            });

        if self.show_help {
            card(ui, |ui| {
                section(ui, "Troubleshooting", Some("The three problems people hit most often."));
                for (title, text) in [
                    ("Bluetooth is off or missing?", "Control needs Bluetooth LE. Without it you can still listen over USB-C or 3.5 mm: the wired audio path still shows up here, and the headphone's own buttons change ANC."),
                    ("“Access denied” while connecting?", "Another device holds the headphone's Bluetooth: turn Bluetooth off on your phone, close the B&W Music app, then remove the headphone in Windows Settings › Bluetooth & devices and pair it again."),
                    ("Connected but nothing changes?", "Every control is confirmed by the headphone before the screen updates. If a change is rejected, the old value snaps back and the reason appears in the bar at the bottom."),
                ] {
                    ui.label(RichText::new(title).size(13.5).color(TEXT));
                    ui.label(RichText::new(text).size(12.0).color(MUTED));
                    ui.add_space(8.0);
                }
                if ui.button("Copy diagnostics to clipboard").clicked() {
                    let diag = format!(
                        "resonate-win\nmodel: {}\nlastMessage: {last_message}\nstatus: {}",
                        status["modelName"].as_str().unwrap_or(""),
                        serde_json::to_string_pretty(status).unwrap_or_default()
                    );
                    ui.ctx().copy_text(diag);
                }
            });
        }

        self.devices_card(ui, devices, scanning, busy);
    }

    #[allow(clippy::too_many_arguments)]
    fn home(
        &mut self,
        ui: &mut egui::Ui,
        status: &Value,
        _connected: bool,
        is_bw: bool,
        _is_five_band: bool,
        device_name: &str,
        model_name: &str,
        audio_path: &str,
        wired: bool,
        battery: Option<i64>,
        charging: bool,
        noise_mode: String,
        ear_detection: bool,
        busy: u32,
        tone_in_flight: bool,
        audio_detail: &str,
        _eq_preset: &str,
        devices: &[Value],
        scanning: bool,
    ) {
        // Hero card.
        egui::Frame::new()
            .fill(CARD)
            .stroke(border())
            .corner_radius(8.0_f32)
            .inner_margin(egui::Margin::same(20))
            .outer_margin(egui::Margin::symmetric(0, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let (bar, _) = ui.allocate_exact_size(egui::vec2(3.0, 28.0), egui::Sense::hover());
                            ui.painter().rect_filled(bar, 2.0, ACCENT);
                            ui.label(RichText::new(device_name).size(26.0).color(TEXT));
                        });
                        ui.horizontal_wrapped(|ui| {
                            if !model_name.is_empty() {
                                pill(ui, model_name, VIOLET);
                            }
                            let path_color = match audio_path {
                                "bt_a2dp" => ACCENT,
                                "usb_audio" => SUCCESS,
                                _ => MUTED,
                            };
                            pill(ui, path_label(audio_path), path_color);
                            if !is_bw {
                                pill(ui, "Apple · audio only", WARN);
                            }
                            if wired {
                                pill(ui, "BLE control active on USB-C", SUCCESS);
                            }
                        });
                        if !audio_detail.is_empty() {
                            ui.add_space(4.0);
                            ui.label(RichText::new(audio_detail).size(11.5).color(MUTED));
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

        if !is_bw {
            self.apple_note(ui, status);
            return;
        }

        // Listening mode quick card.
        card(ui, |ui| {
            section(ui, "Listening mode", Some("Confirmed by the headphone before the selection changes."));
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

        // Wear detection quick toggle.
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("Wear detection").size(15.0).color(TEXT));
                    ui.label(RichText::new("Pauses when you take them off, resumes when you put them on.").size(12.0).color(MUTED));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(on) = toggle(ui, ear_detection) {
                        self.send("wear-sensor", &[if on { "on" } else { "off" }]);
                    }
                });
            });
        });

        if tone_in_flight {
            ui.label(RichText::new("Applying a sound change…").size(11.5).color(WARN));
        }

        // Devices list.
        self.devices_card(ui, devices, scanning, busy);
    }

    // ------------------------------------------------------------ Sound
    fn sound(&mut self, ui: &mut egui::Ui, noise_mode: &str, is_five_band: bool, busy: u32, tone_in_flight: bool, eq_preset: &str, device_name: &str, now: Instant) {
        card(ui, |ui| {
            section(ui, "Listening mode", Some("Off, active noise cancellation or transparency."));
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
        });

        if is_five_band {
            card(ui, |ui| {
                section(ui, "Equalizer · 5-band", Some("Sent only when you press Apply, then confirmed by read-back."));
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
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add_enabled(busy == 0, egui::Button::new("Reset to flat")).clicked() {
                            self.eq5_db = [0.0; 5];
                            self.eq5_dirty = false;
                            self.eq5_hold_until = Some(now + TONE_SETTLE);
                            self.send("eq", &["flat"]);
                        }
                        if ui.add_enabled(busy == 0, egui::Button::new("Apply").fill(ACCENT).corner_radius(5.0_f32)).clicked() {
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
            card(ui, |ui| {
                section(ui, "Tone · Bass / Treble", Some("Live: release the slider and the change is applied and confirmed."));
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
                        ui.label(RichText::new("Applied once per slider release, never mid-drag.").size(11.5).color(MUTED));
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
                ui.label(RichText::new(format!("{} uses 2-band bass/treble; 5-band EQ commands are never sent to it.", if device_name.is_empty() { "This headphone" } else { device_name })).size(10.5).color(MUTED));
            });
        }
    }

    // ------------------------------------------------------------ Device
    #[allow(clippy::too_many_arguments)]
    fn device(
        &mut self,
        ui: &mut egui::Ui,
        status: &Value,
        ear_detection: bool,
        wear_sens: i64,
        standby: i64,
        action_button: String,
        wired: bool,
        busy: u32,
        device_name: &str,
        audio_path: &str,
        audio_detail: &str,
        bw_class: &str,
        model_name: &str,
        last_message: &str,
        mp_devices: &[Value],
    ) {
        // Wear detection.
        let mut wear_tip = "Pick a sensitivity level to see what it does.";
        card(ui, |ui| {
            section(ui, "Wear detection & auto-pause", Some("The headphone pauses and resumes by itself; the app never fakes media keys."));
            ui.horizontal(|ui| {
                ui.label(RichText::new(if ear_detection { "On" } else { "Off" }).size(15.0).color(TEXT));
                ui.add_space(4.0);
                if let Some(on) = toggle(ui, ear_detection) {
                    self.send("wear-sensor", &[if on { "on" } else { "off" }]);
                }
                ui.add_space(8.0);
                if ear_detection {
                    ui.label(RichText::new("Pauses when off · resumes when on").size(12.0).color(SUCCESS));
                } else {
                    ui.label(RichText::new("Music keeps playing when you take them off").size(12.0).color(WARN));
                }
            });
            ui.add_space(10.0);
            ui.label(RichText::new("How quickly it reacts").size(13.0).color(TEXT));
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
            ui.label(RichText::new(if ear_detection { wear_tip.to_string() } else { format!("{wear_tip} (Takes effect when wear detection is on.)") }).size(11.5).color(MUTED));
            ui.add_space(4.0);
            ui.label(RichText::new(format!("Headphones confirm: wear detection {} · {} sensitivity", if ear_detection { "on" } else { "off" }, sensitivity_label(wear_sens))).size(10.5).color(MUTED));
        });

        // Standby + button.
        card(ui, |ui| {
            section(ui, "Standby & action button", None);
            ui.label(RichText::new("Standby timer").size(12.0).color(MUTED));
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
            ui.add_space(8.0);
            ui.label(RichText::new("Action button").size(12.0).color(MUTED));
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

        // Multipoint + name.
        card(ui, |ui| {
            section(ui, "Multipoint & name", None);
            if wired {
                ui.label(RichText::new("Wired audio is active, but the headphone's Bluetooth links can still be managed here.").size(11.5).color(MUTED));
            }
            ui.label(RichText::new("Devices paired to the headphone's multipoint slots.").size(12.0).color(MUTED));
                ui.add_space(4.0);
                if ui.add_enabled(busy == 0, egui::Button::new("List paired devices")).clicked() {
                    self.send("multipoint", &["list"]);
                }
                for d in mp_devices {
                    let id = d["id"].as_i64().unwrap_or(-1);
                    let name = d["name"].as_str().unwrap_or("Unknown");
                    let addr = d["address"].as_str().unwrap_or("");
                    let conn = d["connected"].as_bool().unwrap_or(false);
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{name}")).size(12.5).color(TEXT));
                        if conn {
                            pill(ui, "connected", SUCCESS);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let (label, action) = if conn { ("Disconnect", "disconnect") } else { ("Connect", "connect") };
                            if ui.add_enabled(busy == 0 && id >= 0, egui::Button::new(label).corner_radius(5.0_f32)).clicked() {
                                let id_s = id.to_string();
                                self.send("multipoint", &[action, id_s.as_str()]);
                            }
                            if self.mp_confirm == Some(id) {
                                if ui.add_enabled(busy == 0, egui::Button::new(RichText::new("Really remove?").color(ON_ACCENT)).fill(BAD).corner_radius(5.0_f32)).clicked() {
                                    let id_s = id.to_string();
                                    self.mp_confirm = None;
                                    self.send("multipoint", &["remove", id_s.as_str()]);
                                }
                                if ui.add_enabled(busy == 0, egui::Button::new("Cancel")).clicked() {
                                    self.mp_confirm = None;
                                }
                            } else if ui.add_enabled(busy == 0 && id >= 0, egui::Button::new("Remove").corner_radius(5.0_f32)).on_hover_text("Forget this pairing on the headphone (the device must pair again).").clicked() {
                                self.mp_confirm = Some(id);
                            }
                        });
                    });
                    if !addr.is_empty() {
                        ui.label(RichText::new(addr).size(10.5).color(MUTED));
                    }
                }
                if !mp_devices.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Tip: disconnecting the other device is how you turn multipoint off — the headphone has no single switch.").size(10.5).color(MUTED));
                }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(busy == 0, egui::Button::new("Use model name")).clicked() {
                    self.send("rename", &[if device_name.is_empty() { "Bowers & Wilkins headphone" } else { device_name }]);
                }
                ui.label(RichText::new("Local alias only").size(11.0).color(MUTED));
            });
        });

        // Connection details.
        card(ui, |ui| {
            section(ui, "Connection", None);
            ui.horizontal_wrapped(|ui| {
                pill(ui, path_label(audio_path), if audio_path == "usb_audio" { SUCCESS } else { ACCENT });
                if !model_name.is_empty() {
                    pill(ui, model_name, VIOLET);
                }
                if !bw_class.is_empty() {
                    pill(ui, bw_class, MUTED);
                }
            });
            if !audio_detail.is_empty() {
                ui.add_space(4.0);
                ui.label(RichText::new(audio_detail).size(11.5).color(MUTED));
            }
            ui.add_space(6.0);
            ui.label(RichText::new(format!("Last message: {}", if last_message.is_empty() { "none" } else { last_message })).size(11.0).color(MUTED));
            if ui.button("Copy diagnostics to clipboard").clicked() {
                let diag = format!(
                    "resonate-win\nmodel: {model_name}\nbwClass: {bw_class}\naudioPath: {audio_path}\nlastMessage: {last_message}\nstatus: {}",
                    serde_json::to_string_pretty(status).unwrap_or_default()
                );
                ui.ctx().copy_text(diag);
            }
        });
    }

    fn devices_card(&mut self, ui: &mut egui::Ui, devices: &[Value], scanning: bool, busy: u32) {
        if !self.show_devices {
            return;
        }
        card(ui, |ui| {
            section(ui, "Nearby devices", Some("Found nearby. Press Connect on one to open the control connection."));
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
                        ui.label(RichText::new(shown).color(TEXT));
                        if !addr.is_empty() {
                            ui.label(RichText::new(addr).color(MUTED).size(11.5));
                        }
                        if is_connected {
                            pill(ui, "connected", SUCCESS);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add_enabled(busy == 0, egui::Button::new("Connect")).on_hover_text("Open the control connection to this device.").clicked() {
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

/// A simple app icon: the accent ring on a dark disc.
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
            let (r, g, b, a) = if d <= 26.0 { (18u8, 22u8, 26u8, 255u8) } else { (0, 0, 0, 0) };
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

/// Shows a native error dialog when the app cannot start (no console exists in a
/// release GUI build, so a silent exit would be invisible).
fn show_fatal(text: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
        let title: Vec<u16> = "Resonate".encode_utf16().chain(Some(0)).collect();
        let body: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        unsafe {
            MessageBoxW(std::ptr::null_mut(), body.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("{text}");
    }
}

fn main() {
    update::cleanup_old();
    // OpenGL (glow) is the lighter renderer; Direct3D 12 (wgpu) is the fallback for
    // machines without OpenGL 3.3 (VMs, remote desktop, very old GPUs).
    let force_wgpu = std::env::var("RESONATE_RENDERER")
        .map(|v| v.eq_ignore_ascii_case("wgpu"))
        .unwrap_or(false);
    let options = eframe::NativeOptions {
        renderer: if force_wgpu { eframe::Renderer::Wgpu } else { eframe::Renderer::Glow },
        viewport: egui::ViewportBuilder::default()
            .with_title("Resonate for Windows")
            .with_icon(std::sync::Arc::new(app_icon()))
            .with_inner_size([980.0, 760.0])
            .with_min_inner_size([680.0, 520.0]),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(
        "Resonate",
        options,
        Box::new(|cc| Ok(Box::new(Gui::new(cc)))),
    ) {
        if !force_wgpu {
            // The OpenGL context could not be created: relaunch with the Direct3D 12
            // renderer instead of showing an error.
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).env("RESONATE_RENDERER", "wgpu").spawn();
            }
            std::process::exit(0);
        }
        show_fatal(&format!(
            "Resonate could not start.\n\n{e}\n\nTips: install the latest Windows updates and graphics driver. If the problem continues, report it at github.com/Bamoyski/resonate-win/issues."
        ));
        std::process::exit(1);
    }
}
