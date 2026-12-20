//! Minimal eframe/wgpu window used to measure the renderer's memory floor.
use eframe::egui;

fn main() -> eframe::Result {
    eframe::run_simple_native("min", eframe::NativeOptions::default(), |ctx, _frame| {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label("hello");
        });
    })
}
