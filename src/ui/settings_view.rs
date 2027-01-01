use eframe::egui::{self, RichText, Rounding, Stroke, Vec2};

use crate::config::{
    ClipDuration, Fps, HotkeyConfig, QualityPreset, Resolution, VoiceSensitivity,
};
use crate::hotkeys::{egui_key_to_vk, HotkeyBinding};
use crate::ui::{
    card_frame, HotkeySlot, RustClipApp, ACCENT_AMBER, ACCENT_BLUE, ACCENT_GREEN, TEXT_MUTED,
    TEXT_PRIMARY,
};

pub fn show(app: &mut RustClipApp, ui: &mut egui::Ui, ctx: &egui::Context) {
    let mut config_changed = false;
    let mut hotkeys_changed = false;

    // Handle active hotkey recording before rendering.
    if let Some(slot) = app.listening_hotkey {
        let captured = ctx.input(|input| {
            for ev in &input.events {
                if let egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    repeat: false,
                    ..
                } = ev
                {
                    if *key == egui::Key::Escape {
                        return Some(None);
                    }
                    if let Some(vk) = egui_key_to_vk(*key) {
                        return Some(Some(HotkeyBinding {
                            alt: modifiers.alt,
                            ctrl: modifiers.ctrl,
                            shift: modifiers.shift,
                            win: false,
                            vk,
                        }));
                    }
                }
            }
            None
        });

        if let Some(outcome) = captured {
            if let Some(binding) = outcome {
                match slot {
                    HotkeySlot::SaveClip => app.config.hotkeys.save_clip = binding,
                    HotkeySlot::ToggleRecord => app.config.hotkeys.toggle_record = binding,
                    HotkeySlot::ToggleReplay => app.config.hotkeys.toggle_replay = binding,
                }
                hotkeys_changed = true;
            }
            app.listening_hotkey = None;
        }
    }

    // --- Video Settings ---
    card_frame().show(ui, |ui| {
        ui.label(RichText::new("VIDEO CAPTURE").size(11.0).color(TEXT_MUTED).strong());
        ui.add_space(10.0);

        egui::Grid::new("video_settings_grid")
            .num_columns(2)
            .spacing([20.0, 10.0])
            .show(ui, |ui| {
                // Monitor selection
                ui.label(RichText::new("Monitor").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    let current_label = app
                        .monitors
                        .get(app.config.monitor_index)
                        .map(|m| m.display_label())
                        .unwrap_or_else(|| "Primary Display".to_string());

                    egui::ComboBox::from_id_salt("monitor_combo")
                        .selected_text(current_label)
                        .width(340.0)
                        .show_ui(ui, |ui| {
                            for m in &app.monitors {
                                if ui
                                    .selectable_value(
                                        &mut app.config.monitor_index,
                                        m.index,
                                        m.display_label(),
                                    )
                                    .changed()
                                {
                                    config_changed = true;
                                }
                            }
                        });

                    if ui.small_button("Refresh").clicked() {
                        app.refresh_monitors();
                    }
                });
                ui.end_row();

                // Resolution
                ui.label(RichText::new("Resolution").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    for res in Resolution::all() {
                        if ui
                            .selectable_value(&mut app.config.resolution, *res, res.detail_label())
                            .changed()
                        {
                            config_changed = true;
                        }
                    }
                });
                ui.end_row();

                // FPS
                ui.label(RichText::new("Frame Rate").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    for fps in Fps::all() {
                        if ui
                            .selectable_value(&mut app.config.fps, *fps, fps.label())
                            .changed()
                        {
                            config_changed = true;
                        }
                    }
                });
                ui.end_row();

                // Quality / Bitrate
                ui.label(RichText::new("Quality Preset").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    for q in QualityPreset::all() {
                        let mbps = q.bitrate_mbps(app.config.resolution, app.config.fps);
                        let label = format!("{} ({:.1} Mbps)", q.label(), mbps);
                        if ui
                            .selectable_value(&mut app.config.quality, *q, label)
                            .changed()
                        {
                            config_changed = true;
                        }
                    }
                });
                ui.end_row();

                // Clip Buffer Length
                ui.label(RichText::new("Replay Buffer Length").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    for dur in ClipDuration::all() {
                        let label = format!("Last {}", dur.label());
                        if ui
                            .selectable_value(&mut app.config.clip_duration, *dur, label)
                            .changed()
                        {
                            config_changed = true;
                        }
                    }
                });
                ui.end_row();
            });
    });

    ui.add_space(12.0);

    // --- Audio Settings ---
    card_frame().show(ui, |ui| {
        ui.label(RichText::new("AUDIO").size(11.0).color(TEXT_MUTED).strong());
        ui.add_space(10.0);

        egui::Grid::new("audio_settings_grid")
            .num_columns(2)
            .spacing([20.0, 10.0])
            .show(ui, |ui| {
                if ui
                    .checkbox(&mut app.config.audio.capture_system, "System Audio (Loopback)")
                    .changed()
                {
                    config_changed = true;
                }
                let sys_slider = ui.add_enabled(
                    app.config.audio.capture_system,
                    egui::Slider::new(&mut app.config.audio.system_volume, 0.0..=1.5)
                        .text("Volume")
                        .custom_formatter(|n, _| format!("{:.0}%", n * 100.0)),
                );
                if sys_slider.changed() {
                    config_changed = true;
                }
                ui.end_row();

                if ui
                    .checkbox(&mut app.config.audio.capture_mic, "Microphone")
                    .changed()
                {
                    config_changed = true;
                }
                let mic_slider = ui.add_enabled(
                    app.config.audio.capture_mic,
                    egui::Slider::new(&mut app.config.audio.mic_volume, 0.0..=1.5)
                        .text("Volume")
                        .custom_formatter(|n, _| format!("{:.0}%", n * 100.0)),
                );
                if mic_slider.changed() {
                    config_changed = true;
                }
                ui.end_row();
            });
    });

    ui.add_space(12.0);

    // --- Global Hotkeys ---
    card_frame().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("GLOBAL HOTKEYS").size(11.0).color(TEXT_MUTED).strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Reset Defaults").clicked() {
                    app.config.hotkeys = HotkeyConfig::default();
                    app.listening_hotkey = None;
                    hotkeys_changed = true;
                }
            });
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "Click a hotkey button, then press your desired key combination (Esc cancels).",
            )
            .size(12.0)
            .color(TEXT_MUTED),
        );
        ui.add_space(8.0);

        let rows = [
            (
                HotkeySlot::SaveClip,
                "Save Instant Replay Clip",
                app.config.hotkeys.save_clip.display_name(),
            ),
            (
                HotkeySlot::ToggleRecord,
                "Start / Stop Recording",
                app.config.hotkeys.toggle_record.display_name(),
            ),
            (
                HotkeySlot::ToggleReplay,
                "Toggle Instant Replay Buffer",
                app.config.hotkeys.toggle_replay.display_name(),
            ),
        ];

        egui::Grid::new("hotkeys_grid")
            .num_columns(2)
            .spacing([24.0, 8.0])
            .show(ui, |ui| {
                for (slot, label, current_text) in rows {
                    ui.label(RichText::new(label).color(TEXT_PRIMARY));
                    let is_listening = app.listening_hotkey == Some(slot);
                    let btn_text = if is_listening {
                        "Press keys...".to_string()
                    } else {
                        current_text
                    };
                    let btn = egui::Button::new(
                        RichText::new(btn_text)
                            .strong()
                            .color(if is_listening { ACCENT_AMBER } else { TEXT_PRIMARY }),
                    )
                    .stroke(Stroke::new(
                        1.0_f32,
                        if is_listening { ACCENT_AMBER } else { ACCENT_BLUE },
                    ))
                    .rounding(Rounding::same(6.0))
                    .min_size(Vec2::new(160.0, 30.0));

                    if ui.add(btn).clicked() {
                        app.listening_hotkey = if is_listening { None } else { Some(slot) };
                    }
                    ui.end_row();
                }
            });
    });

    ui.add_space(12.0);

    // --- Voice Clip ---
    card_frame().show(ui, |ui| {
        ui.label(
            RichText::new("VOICE CLIP (WINDOWS SAPI)")
                .size(11.0)
                .color(TEXT_MUTED)
                .strong(),
        );
        ui.add_space(10.0);

        if ui
            .checkbox(
                &mut app.config.voice.enabled,
                "Listen for voice trigger while Instant Replay is active (0% idle CPU/RAM)",
            )
            .changed()
        {
            config_changed = true;
        }

        ui.add_space(8.0);
        egui::Grid::new("voice_settings_grid")
            .num_columns(2)
            .spacing([20.0, 8.0])
            .show(ui, |ui| {
                ui.label(RichText::new("Trigger Phrases").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    let resp = ui.add_enabled(
                        app.config.voice.enabled,
                        egui::TextEdit::singleline(&mut app.config.voice.phrases)
                            .hint_text("clip it, clip that")
                            .desired_width(240.0),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        config_changed = true;
                    }
                    if ui
                        .add_enabled(app.config.voice.enabled, egui::Button::new("Apply"))
                        .clicked()
                    {
                        config_changed = true;
                    }
                });
                ui.end_row();

                ui.label(RichText::new("Sensitivity").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    for s in VoiceSensitivity::all() {
                        if ui
                            .add_enabled(
                                app.config.voice.enabled,
                                egui::SelectableLabel::new(
                                    app.config.voice.sensitivity == *s,
                                    s.label(),
                                ),
                            )
                            .clicked()
                            && app.config.voice.sensitivity != *s
                        {
                            app.config.voice.sensitivity = *s;
                            config_changed = true;
                        }
                    }
                });
                ui.end_row();

                ui.label(RichText::new("Status").color(TEXT_MUTED));
                let (vs, last_heard) = {
                    let st = app.engine.status.read();
                    (st.voice_status.clone(), st.voice_last_heard.clone())
                };
                ui.vertical(|ui| {
                    ui.label(RichText::new(&vs).size(12.5).color(
                        if vs.starts_with("Listening") {
                            ACCENT_GREEN
                        } else {
                            TEXT_MUTED
                        },
                    ));
                    if let Some(heard) = last_heard {
                        ui.label(
                            RichText::new(format!("Last heard: {}", heard))
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                    }
                });
                ui.end_row();
            });
        ui.add_space(4.0);
        ui.label(
            RichText::new("Comma-separated phrases (e.g. \"clip it, clip that\"). Uses built-in offline Windows speech recognition.")
                .size(11.5)
                .color(TEXT_MUTED),
        );
    });

    ui.add_space(12.0);

    // --- Discord Rich Presence ---
    card_frame().show(ui, |ui| {
        ui.label(
            RichText::new("DISCORD RICH PRESENCE")
                .size(11.0)
                .color(TEXT_MUTED)
                .strong(),
        );
        ui.add_space(10.0);

        if ui
            .checkbox(
                &mut app.config.discord.enabled,
                "Show RustClip status in Discord",
            )
            .changed()
        {
            config_changed = true;
        }

        ui.add_space(8.0);
        egui::Grid::new("discord_settings_grid")
            .num_columns(2)
            .spacing([20.0, 8.0])
            .show(ui, |ui| {
                ui.label(RichText::new("Application ID").color(TEXT_MUTED));
                ui.horizontal(|ui| {
                    let resp = ui.add_enabled(
                        app.config.discord.enabled,
                        egui::TextEdit::singleline(&mut app.config.discord.client_id)
                            .hint_text("Paste Discord Application ID...")
                            .desired_width(220.0),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        config_changed = true;
                    }
                    if ui
                        .add_enabled(app.config.discord.enabled, egui::Button::new("Save"))
                        .clicked()
                    {
                        config_changed = true;
                    }
                    if ui.button("Open Developer Portal").clicked() {
                        open_url("https://discord.com/developers/applications");
                    }
                });
                ui.end_row();

                ui.label(RichText::new("Status").color(TEXT_MUTED));
                let ds = app.discord.status.read().clone();
                ui.label(RichText::new(&ds).size(12.5).color(if ds == "Connected" {
                    ACCENT_GREEN
                } else if ds.contains("Invalid") || ds.contains("rejected") {
                    ACCENT_AMBER
                } else {
                    TEXT_MUTED
                }));
                ui.end_row();
            });

        ui.add_space(6.0);
        if ui
            .add_enabled(
                app.config.discord.enabled,
                egui::Checkbox::new(
                    &mut app.config.discord.show_game_name,
                    "Show detected game name in Discord status",
                ),
            )
            .changed()
        {
            config_changed = true;
        }
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Create a free app named \"RustClip\" in the Discord Developer Portal, then copy its Application ID here.",
            )
            .size(11.5)
            .color(TEXT_MUTED),
        );
    });

    ui.add_space(12.0);

    // --- Storage & App Behavior ---
    card_frame().show(ui, |ui| {
        ui.label(
            RichText::new("STORAGE & BEHAVIOR")
                .size(11.0)
                .color(TEXT_MUTED)
                .strong(),
        );
        ui.add_space(10.0);

        ui.horizontal(|ui| {
            ui.label(RichText::new("Output Folder:").color(TEXT_MUTED));
            ui.label(
                RichText::new(app.config.output_dir.to_string_lossy())
                    .color(TEXT_PRIMARY)
                    .size(13.0),
            );
            if ui.button("Browse...").clicked() {
                if let Some(folder) = rfd::FileDialog::new()
                    .set_directory(&app.config.output_dir)
                    .pick_folder()
                {
                    app.config.output_dir = folder;
                    let _ = app.config.ensure_output_dir();
                    app.refresh_clips();
                    config_changed = true;
                }
            }
        });

        ui.add_space(10.0);

        if ui
            .checkbox(
                &mut app.config.organize_by_game,
                "Organize clips & recordings into folders by game name",
            )
            .changed()
        {
            config_changed = true;
        }
        if ui
            .checkbox(
                &mut app.config.minimize_to_tray_on_close,
                "Minimize to system tray when closing window",
            )
            .changed()
        {
            config_changed = true;
        }
        if ui
            .checkbox(
                &mut app.config.start_replay_on_launch,
                "Start Instant Replay automatically when RustClip opens",
            )
            .changed()
        {
            config_changed = true;
        }
        if ui
            .checkbox(
                &mut app.config.show_notifications,
                "Show Windows toast notifications when clips are saved",
            )
            .changed()
        {
            config_changed = true;
        }
        if ui
            .checkbox(
                &mut app.config.play_sound_on_clip,
                "Play notification sound when clipping (chime on save, soft alert on error)",
            )
            .changed()
        {
            config_changed = true;
        }
    });

    if config_changed {
        app.save_and_apply_config();
    }
    if hotkeys_changed {
        app.apply_hotkeys();
    }
}

fn open_url(url: &str) {
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        windows::Win32::UI::Shell::ShellExecuteW(
            None,
            windows::core::w!("open"),
            windows::core::PCWSTR(wide.as_ptr()),
            None,
            None,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
}
