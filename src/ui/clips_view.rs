use eframe::egui::{self, RichText, Rounding, Stroke, Margin};

use crate::clips::{
    delete_clip, format_bytes, open_clip_in_player, open_folder, rename_clip, reveal_in_explorer,
    unique_games, ClipKind,
};
use crate::ui::{
    card_frame, ClipFilter, RustClipApp, ACCENT_BLUE, ACCENT_GREEN, ACCENT_RED, BG_CARD_ALT,
    BORDER_SUBTLE, TEXT_MUTED, TEXT_PRIMARY,
};

pub fn show(app: &mut RustClipApp, ui: &mut egui::Ui) {
    let games = unique_games(&app.clips);
    if let Some(sel) = &app.selected_game_filter {
        if !games.contains(sel) {
            app.selected_game_filter = None;
        }
    }

    // --- Toolbar ---
    card_frame().show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut app.clip_search)
                    .hint_text("Search clips or games...")
                    .desired_width(200.0),
            );
            ui.add_space(8.0);

            for (filter, label) in [
                (ClipFilter::All, "All"),
                (ClipFilter::ClipsOnly, "Clips"),
                (ClipFilter::RecordingsOnly, "Recordings"),
            ] {
                if ui.selectable_label(app.clip_filter == filter, label).clicked() {
                    app.clip_filter = filter;
                }
            }

            ui.add_space(8.0);
            let selected_label = app
                .selected_game_filter
                .clone()
                .unwrap_or_else(|| "All Games".to_string());
            egui::ComboBox::from_id_salt("game_filter_combo")
                .selected_text(selected_label)
                .width(150.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut app.selected_game_filter, None, "All Games");
                    for game in &games {
                        let count = app
                            .clips
                            .iter()
                            .filter(|c| c.game_name.as_deref() == Some(game.as_str()))
                            .count();
                        ui.selectable_value(
                            &mut app.selected_game_filter,
                            Some(game.clone()),
                            format!("{} ({})", game, count),
                        );
                    }
                });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Open Folder").clicked() {
                    if let Some(game) = &app.selected_game_filter {
                        open_folder(&app.config.output_dir.join(game));
                    } else {
                        open_folder(&app.config.output_dir);
                    }
                }
                if ui.button("Refresh").clicked() {
                    app.refresh_clips();
                }
            });
        });
    });

    ui.add_space(12.0);

    let search = app.clip_search.trim().to_lowercase();
    let filtered: Vec<_> = app
        .clips
        .iter()
        .filter(|c| match app.clip_filter {
            ClipFilter::All => true,
            ClipFilter::ClipsOnly => c.kind == ClipKind::Clip,
            ClipFilter::RecordingsOnly => c.kind == ClipKind::Recording,
        })
        .filter(|c| match &app.selected_game_filter {
            Some(game) => c.game_name.as_deref() == Some(game.as_str()),
            None => true,
        })
        .filter(|c| {
            search.is_empty()
                || c.file_name.to_lowercase().contains(&search)
                || c.game_name
                    .as_deref()
                    .map(|g| g.to_lowercase().contains(&search))
                    .unwrap_or(false)
        })
        .cloned()
        .collect();

    if filtered.is_empty() {
        card_frame().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                ui.label(
                    RichText::new("No matching clips found.")
                        .size(15.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!("Output folder: {}", app.config.output_dir.display()))
                        .size(12.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(24.0);
            });
        });
        return;
    }

    let mut do_refresh = false;
    let mut notice: Option<(String, bool)> = None;

    for clip in &filtered {
        let is_renaming = app.renaming_path.as_ref() == Some(&clip.path);
        let is_confirming_delete = app.confirm_delete.as_ref() == Some(&clip.path);

        egui::Frame::none()
            .fill(BG_CARD_ALT)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .rounding(Rounding::same(10.0))
            .inner_margin(Margin::symmetric(14.0, 10.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let badge_color = match clip.kind {
                        ClipKind::Clip => ACCENT_GREEN,
                        ClipKind::Recording => ACCENT_RED,
                        ClipKind::Other => ACCENT_BLUE,
                    };
                    ui.label(
                        RichText::new(clip.kind.badge())
                            .size(11.0)
                            .strong()
                            .color(badge_color),
                    );
                    if let Some(game) = &clip.game_name {
                        ui.label(
                            RichText::new(format!("[{}]", game))
                                .size(11.5)
                                .strong()
                                .color(ACCENT_BLUE),
                        );
                    }
                    ui.add_space(4.0);

                    if is_renaming {
                        ui.add(
                            egui::TextEdit::singleline(&mut app.rename_draft)
                                .desired_width(260.0),
                        );
                        if ui.button("Save").clicked() {
                            match rename_clip(&clip.path, &app.rename_draft) {
                                Ok(new_path) => {
                                    let new_name = new_path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().to_string())
                                        .unwrap_or_default();
                                    notice = Some((format!("Renamed to {}", new_name), false));
                                    app.renaming_path = None;
                                    do_refresh = true;
                                }
                                Err(err) => {
                                    notice = Some((format!("{:#}", err), true));
                                }
                            }
                        }
                        if ui.button("Cancel").clicked() {
                            app.renaming_path = None;
                        }
                    } else {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(&clip.file_name)
                                    .size(13.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{}  ·  {}",
                                    clip.modified.format("%Y-%m-%d %H:%M"),
                                    format_bytes(clip.size_bytes)
                                ))
                                .size(11.5)
                                .color(TEXT_MUTED),
                            );
                        });

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if is_confirming_delete {
                                if ui.button("Cancel").clicked() {
                                    app.confirm_delete = None;
                                }
                                if ui
                                    .button(
                                        RichText::new("Confirm Delete")
                                            .color(ACCENT_RED)
                                            .strong(),
                                    )
                                    .clicked()
                                {
                                    match delete_clip(&clip.path) {
                                        Ok(()) => {
                                            notice = Some((
                                                format!("Deleted {}", clip.file_name),
                                                false,
                                            ));
                                            app.confirm_delete = None;
                                            do_refresh = true;
                                        }
                                        Err(err) => {
                                            notice = Some((format!("{:#}", err), true));
                                        }
                                    }
                                }
                            } else {
                                if ui.small_button("Delete").clicked() {
                                    app.confirm_delete = Some(clip.path.clone());
                                }
                                if ui.small_button("Rename").clicked() {
                                    app.renaming_path = Some(clip.path.clone());
                                    app.rename_draft = clip
                                        .path
                                        .file_stem()
                                        .map(|s| s.to_string_lossy().to_string())
                                        .unwrap_or_default();
                                }
                                if ui.small_button("Explorer").clicked() {
                                    reveal_in_explorer(&clip.path);
                                }
                                if ui
                                    .button(
                                        RichText::new("Play")
                                            .color(ACCENT_BLUE)
                                            .strong(),
                                    )
                                    .clicked()
                                {
                                    open_clip_in_player(&clip.path);
                                }
                            }
                        });
                    }
                });
            });
        ui.add_space(6.0);
    }

    if let Some(n) = notice {
        app.ui_notice = Some(n);
    }
    if do_refresh {
        app.refresh_clips();
    }
}
