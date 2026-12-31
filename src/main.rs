#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod buffer;
mod capture;
mod clips;
mod config;
mod encode;
mod engine;
mod game_detect;
mod hotkeys;
mod tray_and_hotkeys;
mod ui;

use eframe::egui;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use crate::config::AppConfig;
use crate::ui::RustClipApp;

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // Enable crisp Per-Monitor v2 DPI scaling on Windows 10/11.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let config = AppConfig::load();
    let _ = config.ensure_output_dir();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([920.0, 630.0])
            .with_min_inner_size([720.0, 500.0])
            .with_title("RustClip"),
        ..Default::default()
    };

    eframe::run_native(
        "rustclip",
        native_options,
        Box::new(move |cc| Ok(Box::new(RustClipApp::new(cc, config)))),
    )
}
