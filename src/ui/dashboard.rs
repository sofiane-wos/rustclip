use eframe::egui::{self, Color32, ProgressBar, RichText, Rounding, Stroke, Vec2};

use crate::clips::{format_bytes, open_clip_in_player};
use crate::config::{ClipDuration, Fps, Resolution};
use crate::engine::{EngineCommand, EngineStatus};
use crate::ui::{
    card_frame, format_duration, ActiveTab, RustClipApp, ACCENT_BLUE, ACCENT_GREEN, ACCENT_RED,
    BG_CARD_ALT, BORDER_SUBTLE, TEXT_MUTED, TEXT_PRIMARY,
};

pub fn show(app: &mut RustClipApp, ui: &mut egui::Ui, status: &EngineStatus) {
    // --- Status Summary Card ---
    card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("CAPTURE STATUS").size(11.0).color(TEXT_MUTED).strong());
                ui.add_space(4.0);
                let headline = if status.recording_active && status.replay_active {
                    "Recording + Instant Replay Active"
                } else if status.recording_active {
                    "Recording in Progress"
                } else if status.replay_active {
                    "Instant Replay Ready"
                } else {
                    "Idle — Zero Overhead"
                };
                ui.label(RichText::new(headline).size(19.0).strong().color(TEXT_PRIMARY));
                ui.add_space(4.0);
                let monitor_label = app
                    .monitors
                    .get(app.config.monitor_index)
                    .map(|m| format!("Display {} ({}x{})", m.index + 1, m.width, m.height))
                    .unwrap_or_else(|| "Primary Display".to_string());
                ui.label(
                    RichText::new(format!(
                        "{}  ·  {}  ·  {} Mbps  ·  {}",
                        app.config.resolution.label(),
                        app.config.fps.label(),
                        format!(
                            "{:.1}",
                            app.config
                                .quality
                                .bitrate_mbps(app.config.resolution, app.config.fps)
                        ),
                        monitor_label
                    ))
                    .size(13.0)
                    .color(TEXT_MUTED),
                );
                if app.config.organize_by_game {
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(format!("Game Folder: {}", status.detected_game))
                            .size(12.0)
                            .color(ACCENT_BLUE),
                    );
                }
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(format!("Encoder: {}", status.encoder_name))
                            .size(12.0)
                            .color(TEXT_MUTED),
                    );
                    if status.replay_active || status.recording_active {
                        ui.label(
                            RichText::new(format!("Output FPS: {:.1}", status.actual_fps))
                                .size(12.0)
                                .color(ACCENT_GREEN),
                        );
                    }
                    if status.saving_clip {
                        ui.label(
                            RichText::new("Saving clip...")
                                .size(12.0)
                                .strong()
                                .color(ACCENT_BLUE),
                        );
                    }
                    let discord_status = app.discord.status.read().clone();
                    if app.config.discord.enabled {
                        ui.label(
                            RichText::new(format!("Discord: {}", discord_status))
                                .size(11.5)
                                .color(if discord_status == "Connected" {
                                    ACCENT_GREEN
                                } else {
                                    TEXT_MUTED
                                }),
                        );
                    }
                    if app.config.voice.enabled && status.replay_active {
                        ui.label(
                            RichText::new(format!("Voice: {}", status.voice_status))
                                .size(11.5)
                                .color(if status.voice_status.starts_with("Listening") {
                                    ACCENT_GREEN
                                } else {
                                    TEXT_MUTED
                                }),
                        );
                    }
                });
            });
        });

        // Replay buffer fill bar when active.
        if status.replay_active {
            ui.add_space(12.0);
            let target = app.config.clip_duration.as_secs() as f32;
            let fill = (status.buffered_secs as f32 / target).clamp(0.0, 1.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Buffer: {:.1}s / {:.0}s  ({} RAM)",
                        status.buffered_secs.min(target as f64),
                        target,
                        format_bytes(status.buffer_memory_bytes as u64)
                    ))
                    .size(12.0)
                    .color(TEXT_MUTED),
                );
            });
            ui.add_space(4.0);
            ui.add(
                ProgressBar::new(fill)
                    .desired_height(8.0)
                    .fill(ACCENT_GREEN)
                    .rounding(Rounding::same(4.0)),
            );
        }

        if let Some(err) = &status.last_error {
            ui.add_space(8.0);
            ui.label(RichText::new(format!("Error: {}", err)).size(12.0).color(ACCENT_RED));
        } else if let Some(msg) = &status.last_message {
            ui.add_space(8.0);
            ui.label(RichText::new(msg).size(12.0).color(TEXT_MUTED));
        }
    });

    ui.add_space(14.0);

    // --- Primary Controls Row ---
    ui.columns(3, |cols| {
        // Card 1: Instant Replay Toggle
        card_frame().show(&mut cols[0], |ui| {
            ui.label(RichText::new("INSTANT REPLAY").size(11.0).color(TEXT_MUTED).strong());
            ui.add_space(6.0);
            let active = status.replay_active;
            let btn_label = if active {
                "Stop Replay Buffer"
            } else {
                "Enable Instant Replay"
            };
            let btn = egui::Button::new(RichText::new(btn_label).size(14.0).strong().color(
                if active { TEXT_PRIMARY } else { Color32::WHITE },
            ))
            .fill(if active { ACCENT_GREEN } else { BG_CARD_ALT })
            .stroke(Stroke::new(
                1.0_f32,
                if active { ACCENT_GREEN } else { BORDER_SUBTLE },
            ))
            .rounding(Rounding::same(8.0))
            .min_size(Vec2::new(ui.available_width(), 44.0));

            if ui.add(btn).clicked() {
                app.engine.send(EngineCommand::ToggleReplay);
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "Hotkey: {} · Keeps last {}",
                    app.config.hotkeys.toggle_replay.display_name(),
                    app.config.clip_duration.label()
                ))
                .size(11.5)
                .color(TEXT_MUTED),
            );
        });

        // Card 2: Save Clip (30s / 60s)
        card_frame().show(&mut cols[1], |ui| {
            ui.label(RichText::new("SAVE CLIP").size(11.0).color(TEXT_MUTED).strong());
            ui.add_space(6.0);
            let can_clip = status.replay_active && !status.saving_clip;
            ui.horizontal(|ui| {
                let half_w = (ui.available_width() - 8.0) / 2.0;
                let btn30 = egui::Button::new(
                    RichText::new("Clip 30s").size(14.0).strong().color(Color32::WHITE),
                )
                .fill(ACCENT_BLUE)
                .rounding(Rounding::same(8.0))
                .min_size(Vec2::new(half_w, 44.0));

                if ui.add_enabled(can_clip, btn30).clicked() {
                    app.engine
                        .send(EngineCommand::SaveClip { duration_secs: Some(30) });
                }

                let btn60 = egui::Button::new(
                    RichText::new("Clip 60s").size(14.0).strong().color(Color32::WHITE),
                )
                .fill(ACCENT_BLUE)
                .rounding(Rounding::same(8.0))
                .min_size(Vec2::new(half_w, 44.0));

                if ui.add_enabled(can_clip, btn60).clicked() {
                    app.engine
                        .send(EngineCommand::SaveClip { duration_secs: Some(60) });
                }
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "Hotkey: {} · Saves default {}",
                    app.config.hotkeys.save_clip.display_name(),
                    app.config.clip_duration.label()
                ))
                .size(11.5)
                .color(TEXT_MUTED),
            );
        });

        // Card 3: Direct Recording
        card_frame().show(&mut cols[2], |ui| {
            ui.label(RichText::new("RECORDING").size(11.0).color(TEXT_MUTED).strong());
            ui.add_space(6.0);
            let rec = status.recording_active;
            let btn_label = if rec {
                format!("Stop  {}", format_duration(status.recording_elapsed_secs))
            } else {
                "Start Recording".to_string()
            };
            let btn = egui::Button::new(
                RichText::new(btn_label)
                    .size(14.0)
                    .strong()
                    .color(Color32::WHITE),
            )
            .fill(if rec { ACCENT_RED } else { BG_CARD_ALT })
            .stroke(Stroke::new(
                1.0_f32,
                if rec { ACCENT_RED } else { BORDER_SUBTLE },
            ))
            .rounding(Rounding::same(8.0))
            .min_size(Vec2::new(ui.available_width(), 44.0));

            if ui.add(btn).clicked() {
                app.engine.send(EngineCommand::ToggleRecording);
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!(
                    "Hotkey: {} · Direct MP4 save",
                    app.config.hotkeys.toggle_record.display_name()
                ))
                .size(11.5)
                .color(TEXT_MUTED),
            );
        });
    });

    ui.add_space(14.0);

    // --- Quick Settings Card ---
    card_frame().show(ui, |ui| {
        ui.label(RichText::new("QUICK PRESETS").size(11.0).color(TEXT_MUTED).strong());
        ui.add_space(10.0);

        let mut changed = false;

        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Resolution:").size(13.0).color(TEXT_MUTED));
            for res in Resolution::all() {
                let selected = app.config.resolution == *res;
                if ui.selectable_label(selected, RichText::new(res.label()).strong()).clicked()
                    && !selected
                {
                    app.config.resolution = *res;
                    changed = true;
                }
            }

            ui.add_space(18.0);
            ui.label(RichText::new("FPS:").size(13.0).color(TEXT_MUTED));
            for fps in Fps::all() {
                let selected = app.config.fps == *fps;
                if ui
                    .selectable_label(selected, RichText::new(fps.short_label()).strong())
                    .clicked()
                    && !selected
                {
                    app.config.fps = *fps;
                    changed = true;
                }
            }

            ui.add_space(18.0);
            ui.label(RichText::new("Default Clip:").size(13.0).color(TEXT_MUTED));
            for dur in ClipDuration::all() {
                let selected = app.config.clip_duration == *dur;
                if ui.selectable_label(selected, RichText::new(dur.label()).strong()).clicked()
                    && !selected
                {
                    app.config.clip_duration = *dur;
                    changed = true;
                }
            }
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui
                .checkbox(&mut app.config.audio.capture_system, "System Audio")
                .changed()
            {
                changed = true;
            }
            ui.add_space(16.0);
            if ui
                .checkbox(&mut app.config.audio.capture_mic, "Microphone")
                .changed()
            {
                changed = true;
            }
            ui.add_space(16.0);
            if ui
                .checkbox(&mut app.config.voice.enabled, "Voice Clip (\"clip it\")")
                .changed()
            {
                changed = true;
            }
        });

        if changed {
            app.save_and_apply_config();
        }
    });

    ui.add_space(14.0);

    // --- Recent Clips Preview ---
    card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("RECENT CLIPS").size(11.0).color(TEXT_MUTED).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("View All").clicked() {
                    app.refresh_clips();
                    app.active_tab = ActiveTab::Clips;
                }
            });
        });
        ui.add_space(8.0);

        if app.clips.is_empty() {
            ui.label(
                RichText::new(format!(
                    "No clips yet. Enable Instant Replay and press Save Clip (or {}) to capture your first moment!",
                    app.config.hotkeys.save_clip.display_name()
                ))
                .size(13.0)
                .color(TEXT_MUTED),
            );
        } else {
            for clip in app.clips.iter().take(4) {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(clip.kind.badge())
                            .size(11.0)
                            .strong()
                            .color(ACCENT_BLUE),
                    );
                    if let Some(game) = &clip.game_name {
                        ui.label(
                            RichText::new(format!("[{}]", game))
                                .size(11.5)
                                .color(ACCENT_GREEN),
                        );
                    }
                    ui.label(RichText::new(&clip.file_name).size(13.0).color(TEXT_PRIMARY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Play").clicked() {
                            open_clip_in_player(&clip.path);
                        }
                        ui.label(
                            RichText::new(format_bytes(clip.size_bytes))
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    });
                });
                ui.add_space(4.0);
            }
        }
    });
}
