use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Local};
use windows::core::{w, PCWSTR};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipKind {
    Clip,
    Recording,
    Other,
}

impl ClipKind {
    pub fn badge(self) -> &'static str {
        match self {
            ClipKind::Clip => "CLIP",
            ClipKind::Recording => "REC",
            ClipKind::Other => "MP4",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClipEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub game_name: Option<String>,
    pub kind: ClipKind,
    pub size_bytes: u64,
    pub modified: DateTime<Local>,
}

/// Scans `dir` and its direct game subfolders for `.mp4` files, sorted newest-first.
pub fn scan_clips(dir: &Path) -> Vec<ClipEntry> {
    let mut entries = Vec::new();
    scan_dir_entries(dir, None, &mut entries);

    if let Ok(read_dir) = fs::read_dir(dir) {
        for item in read_dir.flatten() {
            let sub = item.path();
            if sub.is_dir() {
                let folder_name = sub
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .filter(|s| !s.is_empty());
                if let Some(name) = folder_name {
                    scan_dir_entries(&sub, Some(name), &mut entries);
                }
            }
        }
    }

    entries.sort_by(|a, b| b.modified.cmp(&a.modified));
    entries
}

fn scan_dir_entries(dir: &Path, game_name: Option<String>, entries: &mut Vec<ClipEntry>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    for item in read_dir.flatten() {
        let path = item.path();
        if !path.is_file() {
            continue;
        }
        let is_mp4 = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("mp4"))
            .unwrap_or(false);
        if !is_mp4 {
            continue;
        }

        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        let kind = if file_name.starts_with("Clip_") {
            ClipKind::Clip
        } else if file_name.starts_with("Recording_") {
            ClipKind::Recording
        } else {
            ClipKind::Other
        };

        let meta = fs::metadata(&path).ok();
        let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified = meta
            .and_then(|m| m.modified().ok())
            .map(DateTime::<Local>::from)
            .unwrap_or_else(Local::now);

        entries.push(ClipEntry {
            path,
            file_name,
            game_name: game_name.clone(),
            kind,
            size_bytes,
            modified,
        });
    }
}

/// Returns sorted unique game folder names found across the scanned clips.
pub fn unique_games(clips: &[ClipEntry]) -> Vec<String> {
    let mut games: Vec<String> = clips
        .iter()
        .filter_map(|c| c.game_name.clone())
        .collect();
    games.sort_by_key(|a| a.to_ascii_lowercase());
    games.dedup();
    games
}

pub fn open_clip_in_player(path: &Path) {
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

pub fn open_folder(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    let wide: Vec<u16> = dir
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

pub fn reveal_in_explorer(path: &Path) {
    let arg = format!("/select,{}", path.display());
    let _ = Command::new("explorer").arg(arg).spawn();
}

pub fn rename_clip(path: &Path, new_stem: &str) -> Result<PathBuf> {
    let clean = new_stem.trim();
    if clean.is_empty() {
        return Err(anyhow!("Filename cannot be empty"));
    }
    if clean.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
        return Err(anyhow!("Filename contains invalid characters"));
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Cannot determine parent directory"))?;
    let mut new_path = parent.join(clean);
    if new_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| !e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(true)
    {
        new_path.set_extension("mp4");
    }
    if new_path.exists() && new_path != path {
        return Err(anyhow!("A file with that name already exists"));
    }
    fs::rename(path, &new_path).with_context(|| format!("Failed to rename {:?}", path))?;
    Ok(new_path)
}

pub fn delete_clip(path: &Path) -> Result<()> {
    fs::remove_file(path).with_context(|| format!("Failed to delete {:?}", path))?;
    Ok(())
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}
