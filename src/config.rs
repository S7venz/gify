use std::{fs, path::PathBuf};

use serde::{Deserialize, Serialize};

pub use crate::encode::Format;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopMode {
    /// Recording ends by itself after `duration_secs`.
    Auto,
    /// Recording runs until the user stops it (with a safety cap).
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Fast,
    Balanced,
    Fine,
}

impl Quality {
    /// NeuQuant sampling factor (1 = best, 30 = fastest).
    pub fn speed(self) -> i32 {
        match self {
            Quality::Fast => 20,
            Quality::Balanced => 10,
            Quality::Fine => 3,
        }
    }
}

/// Interface theme. `System` follows the OS light/dark setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    System,
    Dark,
    Light,
}

/// Hard limit for manual recordings so a forgotten capture cannot fill the disk.
pub const MANUAL_CAP_SECS: u32 = 300;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub hotkey: String,
    pub stop_mode: StopMode,
    pub duration_secs: u32,
    pub fps: u32,
    /// 0 keeps the original width.
    pub max_width: u32,
    pub quality: Quality,
    /// Record HiDPI screens at their logical (1x) size.
    pub downscale_hidpi: bool,
    pub show_cursor: bool,
    pub save_dir: PathBuf,
    pub copy_to_clipboard: bool,
    pub show_preview: bool,
    pub launch_at_login: bool,
    pub appearance: Appearance,
    /// Second hotkey: record the last region again, without selecting.
    pub hotkey_repeat: String,
    pub format: Format,
    /// Error diffusion for smoother gradients (GIF).
    pub dither: bool,
    /// Shrink the file under this many megabytes after recording. 0 = no limit.
    pub size_limit_mb: u32,
    /// Seconds of countdown before recording starts. 0 = none.
    pub countdown_secs: u32,
    /// Show handles to adjust the region, then start with Enter.
    pub confirm_region: bool,
    pub show_clicks: bool,
    pub show_keys: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "Alt+Shift+G".into(),
            stop_mode: StopMode::Auto,
            duration_secs: 10,
            fps: 20,
            max_width: 0,
            quality: Quality::Balanced,
            downscale_hidpi: true,
            show_cursor: true,
            save_dir: default_save_dir(),
            copy_to_clipboard: true,
            show_preview: true,
            launch_at_login: false,
            appearance: Appearance::System,
            hotkey_repeat: "Alt+Shift+R".into(),
            format: Format::Gif,
            dither: false,
            size_limit_mb: 10,
            countdown_secs: 0,
            confirm_region: false,
            show_clicks: false,
            show_keys: false,
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        app_dir().join("config.json")
    }

    pub fn exists() -> bool {
        Self::path().exists()
    }

    pub fn load() -> Self {
        fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let tmp = path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(tmp, path);
            }
        }
    }

    pub fn size_limit(&self) -> Option<u64> {
        (self.size_limit_mb > 0).then(|| self.size_limit_mb as u64 * 1000 * 1000)
    }

    /// Seconds after which a recording is cut automatically.
    pub fn time_limit(&self) -> u32 {
        match self.stop_mode {
            StopMode::Auto => self.duration_secs.clamp(1, MANUAL_CAP_SECS),
            StopMode::Manual => MANUAL_CAP_SECS,
        }
    }
}

/// `%APPDATA%\gify` on Windows, `~/Library/Application Support/gify` on macOS,
/// `~/.config/gify` on Linux.
pub fn app_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("gify")
}

fn default_save_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("gify")
        .join("captures")
}

/// The region of the previous recording, kept apart from the settings so
/// that saving it does not look like a settings change to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LastRegion {
    pub monitor: usize,
    /// Monitor units (points on macOS, pixels elsewhere).
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl LastRegion {
    fn path() -> PathBuf {
        app_dir().join("last-region.json")
    }

    pub fn load() -> Option<Self> {
        fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn save(&self) {
        let _ = fs::create_dir_all(app_dir());
        if let Ok(json) = serde_json::to_string(self) {
            let _ = fs::write(Self::path(), json);
        }
    }
}
