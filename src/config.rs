use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::hotkeys::HotkeyBinding;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    P720,
    P1080,
    P2160,
}

impl Resolution {
    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Resolution::P720 => (1280, 720),
            Resolution::P1080 => (1920, 1080),
            Resolution::P2160 => (3840, 2160),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Resolution::P720 => "720p",
            Resolution::P1080 => "1080p",
            Resolution::P2160 => "4K",
        }
    }

    pub fn detail_label(self) -> &'static str {
        match self {
            Resolution::P720 => "720p (1280x720)",
            Resolution::P1080 => "1080p (1920x1080)",
            Resolution::P2160 => "4K (3840x2160)",
        }
    }

    pub fn all() -> &'static [Resolution] {
        &[Resolution::P720, Resolution::P1080, Resolution::P2160]
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fps {
    Fps30,
    Fps60,
}

impl Fps {
    pub fn as_u32(self) -> u32 {
        match self {
            Fps::Fps30 => 30,
            Fps::Fps60 => 60,
        }
    }

    /// Duration of one frame in 100-nanosecond Media Foundation units.
    pub fn frame_duration_hns(self) -> i64 {
        10_000_000_i64 / self.as_u32() as i64
    }

    pub fn label(self) -> &'static str {
        match self {
            Fps::Fps30 => "30 FPS",
            Fps::Fps60 => "60 FPS",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Fps::Fps30 => "30",
            Fps::Fps60 => "60",
        }
    }

    pub fn all() -> &'static [Fps] {
        &[Fps::Fps30, Fps::Fps60]
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipDuration {
    Sec30,
    Sec60,
}

impl ClipDuration {
    pub fn as_secs(self) -> u64 {
        match self {
            ClipDuration::Sec30 => 30,
            ClipDuration::Sec60 => 60,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ClipDuration::Sec30 => "30s",
            ClipDuration::Sec60 => "60s",
        }
    }

    pub fn all() -> &'static [ClipDuration] {
        &[ClipDuration::Sec30, ClipDuration::Sec60]
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualityPreset {
    Low,
    Balanced,
    High,
}

impl QualityPreset {
    pub fn label(self) -> &'static str {
        match self {
            QualityPreset::Low => "Low",
            QualityPreset::Balanced => "Balanced",
            QualityPreset::High => "High",
        }
    }

    pub fn all() -> &'static [QualityPreset] {
        &[
            QualityPreset::Low,
            QualityPreset::Balanced,
            QualityPreset::High,
        ]
    }

    pub fn bitrate_bps(self, res: Resolution, fps: Fps) -> u32 {
        match (res, fps, self) {
            // 720p
            (Resolution::P720, Fps::Fps30, QualityPreset::Low) => 3_500_000,
            (Resolution::P720, Fps::Fps30, QualityPreset::Balanced) => 5_000_000,
            (Resolution::P720, Fps::Fps30, QualityPreset::High) => 8_000_000,
            (Resolution::P720, Fps::Fps60, QualityPreset::Low) => 5_000_000,
            (Resolution::P720, Fps::Fps60, QualityPreset::Balanced) => 8_000_000,
            (Resolution::P720, Fps::Fps60, QualityPreset::High) => 12_000_000,
            // 1080p
            (Resolution::P1080, Fps::Fps30, QualityPreset::Low) => 6_000_000,
            (Resolution::P1080, Fps::Fps30, QualityPreset::Balanced) => 9_000_000,
            (Resolution::P1080, Fps::Fps30, QualityPreset::High) => 14_000_000,
            (Resolution::P1080, Fps::Fps60, QualityPreset::Low) => 9_000_000,
            (Resolution::P1080, Fps::Fps60, QualityPreset::Balanced) => 14_000_000,
            (Resolution::P1080, Fps::Fps60, QualityPreset::High) => 22_000_000,
            // 4K
            (Resolution::P2160, Fps::Fps30, QualityPreset::Low) => 16_000_000,
            (Resolution::P2160, Fps::Fps30, QualityPreset::Balanced) => 24_000_000,
            (Resolution::P2160, Fps::Fps30, QualityPreset::High) => 35_000_000,
            (Resolution::P2160, Fps::Fps60, QualityPreset::Low) => 24_000_000,
            (Resolution::P2160, Fps::Fps60, QualityPreset::Balanced) => 35_000_000,
            (Resolution::P2160, Fps::Fps60, QualityPreset::High) => 50_000_000,
        }
    }

    pub fn bitrate_mbps(self, res: Resolution, fps: Fps) -> f32 {
        self.bitrate_bps(res, fps) as f32 / 1_000_000.0
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AudioConfig {
    pub capture_system: bool,
    pub system_volume: f32,
    pub capture_mic: bool,
    pub mic_volume: f32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            capture_system: true,
            system_volume: 1.0,
            capture_mic: false,
            mic_volume: 1.0,
        }
    }
}

impl AudioConfig {
    pub fn any_enabled(&self) -> bool {
        self.capture_system || self.capture_mic
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HotkeyConfig {
    pub save_clip: HotkeyBinding,
    pub toggle_record: HotkeyBinding,
    pub toggle_replay: HotkeyBinding,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            // Alt + F10
            save_clip: HotkeyBinding {
                alt: true,
                ctrl: false,
                shift: false,
                win: false,
                vk: 0x79,
            },
            // Alt + F9
            toggle_record: HotkeyBinding {
                alt: true,
                ctrl: false,
                shift: false,
                win: false,
                vk: 0x78,
            },
            // Alt + F8
            toggle_replay: HotkeyBinding {
                alt: true,
                ctrl: false,
                shift: false,
                win: false,
                vk: 0x77,
            },
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceSensitivity {
    Strict,
    Balanced,
    Sensitive,
}

impl Default for VoiceSensitivity {
    fn default() -> Self {
        VoiceSensitivity::Balanced
    }
}

impl VoiceSensitivity {
    pub fn label(self) -> &'static str {
        match self {
            VoiceSensitivity::Strict => "Strict",
            VoiceSensitivity::Balanced => "Balanced",
            VoiceSensitivity::Sensitive => "Sensitive",
        }
    }

    pub fn min_confidence(self) -> f32 {
        match self {
            VoiceSensitivity::Strict => 0.75,
            VoiceSensitivity::Balanced => 0.48,
            VoiceSensitivity::Sensitive => 0.30,
        }
    }

    pub fn all() -> &'static [VoiceSensitivity] {
        &[
            VoiceSensitivity::Strict,
            VoiceSensitivity::Balanced,
            VoiceSensitivity::Sensitive,
        ]
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct VoiceConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_voice_phrases")]
    pub phrases: String,
    #[serde(default)]
    pub sensitivity: VoiceSensitivity,
}

fn default_voice_phrases() -> String {
    "clip it, clip that".to_string()
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            phrases: default_voice_phrases(),
            sensitivity: VoiceSensitivity::Balanced,
        }
    }
}

impl VoiceConfig {
    pub fn parsed_phrases(&self) -> Vec<String> {
        let list: Vec<String> = self
            .phrases
            .split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();
        if list.is_empty() {
            vec!["clip it".to_string()]
        } else {
            list
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct DiscordConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub client_id: String,
    #[serde(default = "default_true")]
    pub show_game_name: bool,
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            client_id: String::new(),
            show_game_name: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AppConfig {
    pub resolution: Resolution,
    pub fps: Fps,
    pub clip_duration: ClipDuration,
    pub quality: QualityPreset,
    pub monitor_index: usize,
    pub output_dir: PathBuf,
    #[serde(default = "default_true")]
    pub organize_by_game: bool,
    pub audio: AudioConfig,
    pub hotkeys: HotkeyConfig,
    pub minimize_to_tray_on_close: bool,
    pub start_replay_on_launch: bool,
    pub show_notifications: bool,
    #[serde(default = "default_true")]
    pub play_sound_on_clip: bool,
    #[serde(default)]
    pub voice: VoiceConfig,
    #[serde(default)]
    pub discord: DiscordConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        let output_dir = dirs::video_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("RustClip");

        Self {
            resolution: Resolution::P1080,
            fps: Fps::Fps60,
            clip_duration: ClipDuration::Sec30,
            quality: QualityPreset::Balanced,
            monitor_index: 0,
            output_dir,
            organize_by_game: true,
            audio: AudioConfig::default(),
            hotkeys: HotkeyConfig::default(),
            minimize_to_tray_on_close: true,
            start_replay_on_launch: false,
            show_notifications: true,
            play_sound_on_clip: true,
            voice: VoiceConfig::default(),
            discord: DiscordConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("RustClip")
            .join("config.toml")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            match toml::from_str::<AppConfig>(&raw) {
                Ok(cfg) => return cfg,
                Err(err) => {
                    log::warn!("Failed to parse config at {:?}: {}. Using defaults.", path, err);
                }
            }
        }
        Self::default()
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create config directory {:?}", parent))?;
        }
        let body = toml::to_string_pretty(self).context("Failed to serialize config")?;
        fs::write(&path, body)
            .with_context(|| format!("Failed to write config file {:?}", path))?;
        Ok(())
    }

    pub fn ensure_output_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.output_dir)
            .with_context(|| format!("Failed to create output directory {:?}", self.output_dir))?;
        Ok(())
    }

    pub fn target_dir_for_game(&self, game_name: &str) -> PathBuf {
        if self.organize_by_game {
            self.output_dir
                .join(crate::game_detect::sanitize_folder_name(game_name))
        } else {
            self.output_dir.clone()
        }
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.quality.bitrate_bps(self.resolution, self.fps)
    }

    /// True if changing from `self` to `other` requires recreating the capture/encoder pipeline.
    pub fn capture_params_changed(&self, other: &AppConfig) -> bool {
        self.resolution != other.resolution
            || self.fps != other.fps
            || self.quality != other.quality
            || self.monitor_index != other.monitor_index
            || self.audio.capture_system != other.audio.capture_system
            || self.audio.capture_mic != other.audio.capture_mic
    }
}
