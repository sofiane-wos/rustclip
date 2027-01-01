mod clips_view;
mod dashboard;
mod settings_view;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{
    self, Color32, FontId, Margin, RichText, Rounding, Stroke, Vec2, ViewportCommand,
};

use crate::capture::{enumerate_monitors, MonitorInfo};
use crate::clips::{scan_clips, ClipEntry};
use crate::config::AppConfig;
use crate::discord::{DiscordPresenceHandle, PresenceSnapshot};
use crate::engine::{EngineCommand, EngineEvent, EngineHandle, EngineStatus};
use crate::tray_and_hotkeys::{TrayEvent, TrayHandle};

pub const BG_DARK: Color32 = Color32::from_rgb(15, 18, 24);
pub const BG_CARD: Color32 = Color32::from_rgb(24, 29, 39);
pub const BG_CARD_ALT: Color32 = Color32::from_rgb(31, 38, 51);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(44, 53, 70);
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 240, 246);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(142, 154, 176);
pub const ACCENT_BLUE: Color32 = Color32::from_rgb(59, 130, 246);
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(16, 185, 129);
pub const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveTab {
    Dashboard,
    Clips,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipFilter {
    All,
    ClipsOnly,
    RecordingsOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeySlot {
    SaveClip,
    ToggleRecord,
    ToggleReplay,
}

pub struct RustClipApp {
    pub config: AppConfig,
    pub engine: EngineHandle,
    pub tray: TrayHandle,
    pub discord: DiscordPresenceHandle,
    tray_rx: Receiver<TrayEvent>,
    engine_rx: Receiver<EngineEvent>,
    pub active_tab: ActiveTab,
    pub monitors: Vec<MonitorInfo>,
    pub clips: Vec<ClipEntry>,
    pub clip_search: String,
    pub clip_filter: ClipFilter,
    pub selected_game_filter: Option<String>,
    pub renaming_path: Option<std::path::PathBuf>,
    pub rename_draft: String,
    pub confirm_delete: Option<std::path::PathBuf>,
    pub listening_hotkey: Option<HotkeySlot>,
    pub ui_notice: Option<(String, bool)>,
    hidden_in_tray: bool,
    quitting: bool,
    force_quit: Arc<AtomicBool>,
}

impl RustClipApp {
    pub fn new(cc: &eframe::CreationContext<'_>, config: AppConfig) -> Self {
        apply_theme(&cc.egui_ctx);

        let (tray_tx, tray_rx) = mpsc::channel::<TrayEvent>();
        let (engine_tx, engine_rx) = mpsc::channel::<EngineEvent>();
        let force_quit = Arc::new(AtomicBool::new(false));

        let tray = TrayHandle::spawn(
            config.hotkeys.clone(),
            tray_tx,
            Arc::clone(&force_quit),
            cc.egui_ctx.clone(),
        );
        let engine = EngineHandle::start(
            config.clone(),
            engine_tx,
            Some(tray.clone()),
            cc.egui_ctx.clone(),
        );
        // Connect tray & global hotkeys straight to engine so clipping works even when hidden in tray.
        tray.attach_engine(engine.cmd_sender());

        let discord = DiscordPresenceHandle::start(build_presence_snapshot(
            &config,
            &engine.status.read().clone(),
        ));

        if config.start_replay_on_launch {
            engine.send(EngineCommand::StartReplay);
        }

        let monitors = enumerate_monitors();
        let clips = scan_clips(&config.output_dir);

        Self {
            config,
            engine,
            tray,
            discord,
            tray_rx,
            engine_rx,
            active_tab: ActiveTab::Dashboard,
            monitors,
            clips,
            clip_search: String::new(),
            clip_filter: ClipFilter::All,
            selected_game_filter: None,
            renaming_path: None,
            rename_draft: String::new(),
            confirm_delete: None,
            listening_hotkey: None,
            ui_notice: None,
            hidden_in_tray: false,
            quitting: false,
            force_quit,
        }
    }

    pub fn save_and_apply_config(&mut self) {
        if let Err(err) = self.config.save() {
            self.ui_notice = Some((format!("Failed to save config: {:#}", err), true));
        }
        self.engine.send(EngineCommand::UpdateConfig(self.config.clone()));
    }

    pub fn apply_hotkeys(&mut self) {
        if let Err(err) = self.config.save() {
            self.ui_notice = Some((format!("Failed to save hotkeys: {:#}", err), true));
        }
        self.tray.update_hotkeys(self.config.hotkeys.clone());
    }

    pub fn refresh_clips(&mut self) {
        self.clips = scan_clips(&self.config.output_dir);
    }

    pub fn refresh_monitors(&mut self) {
        self.monitors = enumerate_monitors();
        if self.config.monitor_index >= self.monitors.len() {
            self.config.monitor_index = 0;
        }
    }

    fn process_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.tray_rx.try_recv() {
            match ev {
                TrayEvent::ShowWindow => {
                    self.hidden_in_tray = false;
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
            }
        }

        while let Ok(ev) = self.engine_rx.try_recv() {
            match ev {
                EngineEvent::ClipSaved { path, duration_secs, size_bytes } => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    self.ui_notice = Some((
                        format!(
                            "Saved clip: {} ({:.1}s · {})",
                            name,
                            duration_secs,
                            crate::clips::format_bytes(size_bytes)
                        ),
                        false,
                    ));
                    self.refresh_clips();
                }
                EngineEvent::RecordingSaved { path, duration_secs, size_bytes } => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    self.ui_notice = Some((
                        format!(
                            "Saved recording: {} ({:.1}s · {})",
                            name,
                            duration_secs,
                            crate::clips::format_bytes(size_bytes)
                        ),
                        false,
                    ));
                    self.refresh_clips();
                }
                EngineEvent::Info(msg) => {
                    self.ui_notice = Some((msg, false));
                }
                EngineEvent::Error(msg) => {
                    self.ui_notice = Some((msg, true));
                }
            }
        }
    }
}

impl eframe::App for RustClipApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_events(ctx);

        // Minimize to tray on close (unless the user explicitly chose Quit from the tray or UI).
        if self.force_quit.load(Ordering::SeqCst) {
            self.quitting = true;
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            if self.config.minimize_to_tray_on_close {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                self.hidden_in_tray = true;
                if self.config.show_notifications {
                    self.tray.show_toast(
                        "RustClip is still running",
                        "Minimized to system tray. Right-click the icon to quit.",
                    );
                }
            } else {
                self.quitting = true;
            }
        }

        let status = self.engine.status.read().clone();
        self.discord.update(build_presence_snapshot(&self.config, &status));

        // Only schedule timer repaints when the window is visible and capture is active.
        if !self.hidden_in_tray && (status.replay_active || status.recording_active || status.saving_clip) {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        // Top navigation header bar.
        egui::TopBottomPanel::top("header_bar")
            .exact_height(56.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(19, 23, 32))
                    .inner_margin(Margin::symmetric(18.0, 8.0))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    // Brand title
                    let dot_color = if status.recording_active {
                        ACCENT_RED
                    } else if status.replay_active {
                        ACCENT_GREEN
                    } else {
                        ACCENT_BLUE
                    };
                    ui.colored_label(dot_color, RichText::new("●").size(16.0));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("RustClip")
                            .font(FontId::proportional(20.0))
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    ui.add_space(20.0);

                    // Navigation tabs
                    for (tab, label) in [
                        (ActiveTab::Dashboard, "Dashboard"),
                        (ActiveTab::Clips, "Clips"),
                        (ActiveTab::Settings, "Settings"),
                    ] {
                        let selected = self.active_tab == tab;
                        let btn = egui::Button::new(
                            RichText::new(label)
                                .size(14.0)
                                .color(if selected { TEXT_PRIMARY } else { TEXT_MUTED })
                                .strong(),
                        )
                        .fill(if selected { BG_CARD_ALT } else { Color32::TRANSPARENT })
                        .stroke(if selected {
                            Stroke::new(1.0_f32, ACCENT_BLUE)
                        } else {
                            Stroke::NONE
                        })
                        .rounding(Rounding::same(8.0))
                        .min_size(Vec2::new(88.0, 32.0));

                        if ui.add(btn).clicked() {
                            if tab == ActiveTab::Clips {
                                self.refresh_clips();
                            }
                            self.active_tab = tab;
                            self.listening_hotkey = None;
                        }
                        ui.add_space(4.0);
                    }

                    // Right-aligned live status badge.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (badge_text, badge_color) = if status.recording_active {
                            (
                                format!("REC {}", format_duration(status.recording_elapsed_secs)),
                                ACCENT_RED,
                            )
                        } else if status.replay_active {
                            ("REPLAY ON".to_string(), ACCENT_GREEN)
                        } else {
                            ("IDLE".to_string(), TEXT_MUTED)
                        };

                        egui::Frame::none()
                            .fill(Color32::from_rgba_unmultiplied(
                                badge_color.r(),
                                badge_color.g(),
                                badge_color.b(),
                                32,
                            ))
                            .stroke(Stroke::new(1.0_f32, badge_color))
                            .rounding(Rounding::same(12.0))
                            .inner_margin(Margin::symmetric(12.0, 4.0))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(badge_text)
                                        .size(12.0)
                                        .strong()
                                        .color(badge_color),
                                );
                            });
                    });
                });
            });

        // Main content area.
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG_DARK)
                    .inner_margin(Margin::same(18.0)),
            )
            .show(ctx, |ui| {
                // Optional dismissible notice banner.
                if let Some((msg, is_err)) = self.ui_notice.clone() {
                    let accent = if is_err { ACCENT_RED } else { ACCENT_GREEN };
                    egui::Frame::none()
                        .fill(Color32::from_rgba_unmultiplied(
                            accent.r(),
                            accent.g(),
                            accent.b(),
                            26,
                        ))
                        .stroke(Stroke::new(1.0_f32, accent))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(12.0, 8.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&msg).color(TEXT_PRIMARY).size(13.0));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Dismiss").clicked() {
                                            self.ui_notice = None;
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(10.0);
                }

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.active_tab {
                        ActiveTab::Dashboard => dashboard::show(self, ui, &status),
                        ActiveTab::Clips => clips_view::show(self, ui),
                        ActiveTab::Settings => settings_view::show(self, ui, ctx),
                    });
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.discord.shutdown();
        self.engine.shutdown();
        self.tray.shutdown();
    }
}

fn build_presence_snapshot(config: &AppConfig, status: &EngineStatus) -> PresenceSnapshot {
    PresenceSnapshot {
        enabled: config.discord.enabled,
        client_id: config.discord.client_id.clone(),
        show_game_name: config.discord.show_game_name,
        replay_active: status.replay_active,
        recording_active: status.recording_active,
        clip_secs: config.clip_duration.as_secs(),
        resolution_label: config.resolution.label().to_string(),
        fps_label: config.fps.label().to_string(),
        detected_game: status.detected_game.clone(),
    }
}

pub fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(Rounding::same(12.0))
        .inner_margin(Margin::same(16.0))
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{:02}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_DARK;
    visuals.panel_fill = BG_DARK;
    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.inactive.bg_fill = BG_CARD_ALT;
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(41, 50, 68);
    visuals.widgets.active.bg_fill = ACCENT_BLUE;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.rounding = Rounding::same(8.0);
    visuals.widgets.hovered.rounding = Rounding::same(8.0);
    visuals.widgets.active.rounding = Rounding::same(8.0);
    visuals.override_text_color = Some(TEXT_PRIMARY);
    ctx.set_visuals(visuals);
}
