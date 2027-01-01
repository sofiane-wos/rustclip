#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod buffer;
mod capture;
mod clips;
mod config;
mod discord;
mod encode;
mod engine;
mod game_detect;
mod hotkeys;
mod sound;
mod tray_and_hotkeys;
mod ui;
mod voice;

use eframe::egui;
use windows::core::w;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, LPARAM, WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, HWND_MESSAGE, MessageBoxW, PostMessageW, MB_ICONINFORMATION, MB_OK,
    MB_SETFOREGROUND,
};

use crate::config::AppConfig;
use crate::tray_and_hotkeys::{TRAY_WINDOW_CLASS, WM_BRING_TO_FRONT};
use crate::ui::RustClipApp;

struct SingleInstanceGuard(HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn acquire_single_instance() -> Option<SingleInstanceGuard> {
    let handle = unsafe { CreateMutexW(None, false, w!("Local\\RustClip_SingleInstance_v1")) };
    match handle {
        Ok(h) => {
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe {
                    let _ = CloseHandle(h);
                }
                None
            } else {
                Some(SingleInstanceGuard(h))
            }
        }
        Err(_) => None,
    }
}

fn notify_existing_instance() {
    unsafe {
        if let Ok(existing) = FindWindowExW(HWND_MESSAGE, None, TRAY_WINDOW_CLASS, None) {
            if !existing.0.is_null() {
                let _ = PostMessageW(existing, WM_BRING_TO_FRONT, WPARAM(0), LPARAM(0));
            }
        }
        let _ = MessageBoxW(
            None,
            w!("RustClip is already running.\n\nThe existing window has been brought to the front (or check your system tray)."),
            w!("RustClip"),
            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
        );
    }
}

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // Enforce a single running instance so duplicate tray icons / hotkey conflicts cannot happen.
    let _instance_guard = match acquire_single_instance() {
        Some(guard) => guard,
        None => {
            notify_existing_instance();
            return Ok(());
        }
    };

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
