//! Persisted user settings and well-known paths. The tray process owns the
//! file; the UI edits a copy and sends it back through IPC.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use serde::{Deserialize, Serialize};
use switchboard_capture::{AppChoice, EngineConfig, Quality, VideoCodec};
use switchboard_project::{CaptionStyle, Facecam, files};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub replay_enabled: bool,
    pub replay_seconds: u32,
    pub display_index: usize,
    pub display_id: Option<String>,
    pub capture_app: Option<AppChoice>,
    pub fps: u32,
    /// Output height; the source is never upscaled.
    pub resolution: u32,
    pub quality: Quality,
    pub codec: VideoCodec,
    pub game_audio: bool,
    pub chat_audio: bool,
    pub microphone: bool,
    /// None: every app (Game) / the Discord app (Chat) / Windows default (Mic).
    pub game_device: Option<String>,
    pub chat_device: Option<String>,
    pub mic_device: Option<String>,
    pub cursor: bool,
    /// Write `<clip>.cursor.json` (pointer path and clicks) beside each clip.
    pub cursor_track: bool,
    pub hotkey: String,
    pub record_hotkey: String,
    pub voice_save: bool,
    pub voice_phrase: String,
    pub session_video: SessionVideo,
    pub session_limit_gb: Option<u32>,
    pub record_apps: Vec<switchboard_capture::AppChoice>,
    pub caption_language: String,
    pub vertical_clips: VerticalClips,
    pub clips_dir: Option<PathBuf>,
    pub show_toast: bool,
    pub save_glow: bool,
    pub start_with_windows: bool,
    pub auto_capture: switchboard_autocapture::AutoCaptureSettings,
    /// Levels new edits start with: Game, Chat, Microphone (0..=100).
    pub default_levels: [u8; 3],
    /// Check for, download and stage new versions in the background.
    pub auto_update: bool,
    /// On-screen 9:16 framing guide for short-form content.
    pub vertical_guide: VerticalGuide,
}

const SMALLER_FPS: u32 = 60;
const SMALLER_HEIGHT: u32 = 1080;
const SESSION_RING_SECONDS: u32 = 30;
const SMALLEST_SESSION_LIMIT_GB: u32 = 10;
const MAX_RECORD_APPS: usize = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionVideo {
    #[default]
    SameAsReplay,
    Smaller,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerticalLayout {
    #[default]
    Gameplay,
    WholeScreen,
    Facecam,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerticalClips {
    pub layout: VerticalLayout,
    pub side: f64,
    pub facecam: Facecam,
    pub captions: Option<CaptionStyle>,
}

impl Default for VerticalClips {
    fn default() -> Self {
        VerticalClips { layout: VerticalLayout::default(), side: 0.5, facecam: Facecam::default(), captions: None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuideColor {
    White,
    Violet,
    Lime,
}

impl GuideColor {
    pub fn rgb(self) -> u32 {
        match self {
            GuideColor::White => 0xffffff,
            GuideColor::Violet => 0xb9aaff,
            GuideColor::Lime => 0xcefa76,
        }
    }
}

/// A click-through outline on screen showing what a 9:16 crop keeps. It is a
/// framing aid only: it never appears in clips and never crops them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerticalGuide {
    pub enabled: bool,
    /// Display to draw on; None follows the captured display.
    pub display_index: Option<usize>,
    pub display_id: Option<String>,
    /// Frame height as a percentage of the largest 9:16 frame that fits (25..=100).
    pub size: u8,
    /// Free space left of / above the frame, as a percentage (0..=100, 50 = centred).
    pub horizontal: u8,
    pub vertical: u8,
    /// How much to darken outside the frame (0..=80 %).
    pub dim: u8,
    pub color: GuideColor,
}

impl Default for VerticalGuide {
    fn default() -> Self {
        VerticalGuide { enabled: false, display_index: None, display_id: None, size: 100, horizontal: 50, vertical: 50, dim: 35, color: GuideColor::White }
    }
}

impl VerticalGuide {
    pub fn sanitized(mut self) -> VerticalGuide {
        self.size = self.size.clamp(25, 100);
        self.horizontal = self.horizontal.min(100);
        self.vertical = self.vertical.min(100);
        self.dim = self.dim.min(80);
        self
    }

    /// The frame on a `w` x `h` display, as (x, y, width, height) in that
    /// display's pixels: exactly 9:16, never larger than the display.
    pub fn frame(&self, w: i32, h: i32) -> (i32, i32, i32, i32) {
        let largest = (h as f64 / 16.0).min(w as f64 / 9.0);
        let unit = ((largest * self.size as f64 / 100.0).floor() as i32).max(1);
        let (fw, fh) = (unit * 9, unit * 16);
        let x = ((w - fw).max(0) as f64 * self.horizontal as f64 / 100.0).round() as i32;
        let y = ((h - fh).max(0) as f64 * self.vertical as f64 / 100.0).round() as i32;
        (x, y, fw, fh)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            replay_enabled: true,
            replay_seconds: 60,
            display_index: 0,
            display_id: None,
            capture_app: None,
            fps: 60,
            resolution: 1440,
            quality: Quality::High,
            codec: VideoCodec::H264,
            game_audio: true,
            chat_audio: true,
            microphone: true,
            game_device: None,
            chat_device: None,
            mic_device: None,
            cursor: false,
            cursor_track: true,
            hotkey: "Ctrl+Shift+F10".into(),
            record_hotkey: "Ctrl+Shift+F9".into(),
            voice_save: false,
            voice_phrase: crate::voice::DEFAULT_PHRASE.into(),
            session_video: SessionVideo::default(),
            session_limit_gb: None,
            record_apps: Vec::new(),
            caption_language: crate::transcribe::windows_language(),
            vertical_clips: VerticalClips::default(),
            clips_dir: None,
            show_toast: true,
            save_glow: true,
            start_with_windows: false,
            auto_capture: Default::default(),
            default_levels: [100, 100, 100],
            auto_update: true,
            vertical_guide: VerticalGuide::default(),
        }
    }
}

static UNREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn keep_damaged(path: &std::path::Path) -> std::io::Result<()> {
    let copy = path.with_extension(format!("invalid-{}.json", switchboard_project::now_ms()));
    match std::fs::copy(path, &copy) {
        Ok(_) => switchboard_log::log!("{} couldn't be read; the original is kept as {}", path.display(), copy.display()),
        Err(e) => {
            switchboard_log::log!("{} couldn't be read or copied: {e}", path.display());
            return Err(e);
        }
    }
    Ok(())
}

impl Settings {
    pub fn load() -> Settings {
        let read = files::read(&settings_path());
        UNREAD.store(read.is_err(), Ordering::Relaxed);
        let Ok(Some(bytes)) = read else { return Settings::default() };
        serde_json::from_slice::<Settings>(&bytes).unwrap_or_else(|_| Settings::readable_part(&bytes)).sanitized()
    }

    fn readable_part(bytes: &[u8]) -> Settings {
        let mut settings = Settings::default();
        let Ok(serde_json::Value::Object(raw)) = serde_json::from_slice(bytes) else { return settings };
        for (key, value) in raw {
            let Ok(mut trial) = serde_json::to_value(&settings) else { continue };
            trial[key] = value;
            if let Ok(accepted) = serde_json::from_value(trial) {
                settings = accepted;
            }
        }
        settings
    }

    pub fn repair() {
        let path = settings_path();
        let Ok(Some(bytes)) = files::read(&path) else { return };
        if serde_json::from_slice::<Settings>(&bytes).is_err() && keep_damaged(&path).is_ok() {
            let _ = Settings::readable_part(&bytes).sanitized().save();
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        if UNREAD.load(Ordering::Relaxed) {
            keep_damaged(&settings_path())?;
            UNREAD.store(false, Ordering::Relaxed);
        }
        files::write(&settings_path(), &serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)
    }

    pub fn sanitized(mut self) -> Settings {
        self.replay_seconds = self.replay_seconds.clamp(10, 20 * 60);
        self.fps = match self.fps {
            0..=45 => 30,
            46..=90 => 60,
            91..=130 => 120,
            _ => 144,
        };
        self.resolution = self.resolution.clamp(480, 2160);
        self.auto_capture = self.auto_capture.sanitized();
        self.default_levels = self.default_levels.map(|v| v.min(100));
        self.vertical_guide = self.vertical_guide.sanitized();
        self.session_limit_gb = self.session_limit_gb.map(|gb| gb.max(SMALLEST_SESSION_LIMIT_GB));
        self.record_apps.truncate(MAX_RECORD_APPS);
        self.voice_phrase = crate::voice::clean_phrase(&self.voice_phrase);
        self
    }

    pub fn clips_dir(&self) -> PathBuf {
        self.clips_dir.clone().unwrap_or_else(default_clips_dir)
    }

    /// Settings that require restarting capture when they change.
    pub fn engine_key(&self) -> impl PartialEq + use<> {
        (
            self.replay_seconds,
            (self.display_index, self.capture_app.as_ref().map(|a| a.key.clone())),
            self.fps,
            self.resolution,
            (self.quality, self.codec),
            self.game_audio,
            self.chat_audio,
            self.microphone,
            // Paired: tuples compare only up to 12 fields.
            (self.cursor, self.cursor_track),
            self.game_device.clone(),
            self.chat_device.clone(),
            self.mic_device.clone(),
        )
    }

    pub fn session_config(&self) -> EngineConfig {
        let same = self.engine_config();
        match self.session_video {
            SessionVideo::SameAsReplay => same,
            SessionVideo::Smaller if self.fps <= SMALLER_FPS && self.resolution <= SMALLER_HEIGHT && self.quality != Quality::Ultra => same,
            SessionVideo::Smaller => EngineConfig {
                fps: self.fps.min(SMALLER_FPS),
                target_height: self.resolution.min(SMALLER_HEIGHT),
                quality: if self.quality == Quality::Ultra { Quality::High } else { self.quality },
                replay_seconds: SESSION_RING_SECONDS,
                cursor_track: false,
                ..same
            },
        }
    }

    pub fn session_needs_own_engine(&self) -> bool {
        let (session, replay) = (self.session_config(), self.engine_config());
        (session.fps, session.target_height, session.quality) != (replay.fps, replay.target_height, replay.quality)
    }

    pub fn engine_config(&self) -> EngineConfig {
        EngineConfig {
            display_index: self.display_index,
            app: self.capture_app.clone(),
            fps: self.fps,
            target_height: self.resolution,
            quality: self.quality,
            codec: self.codec,
            replay_seconds: self.replay_seconds,
            game_audio: self.game_audio,
            chat_audio: self.chat_audio,
            microphone: self.microphone,
            game_device: self.game_device.clone(),
            chat_device: self.chat_device.clone(),
            mic_device: self.mic_device.clone(),
            cursor: self.cursor,
            cursor_track: self.cursor_track,
            cache_dir: data_dir().join("ReplayCache"),
        }
    }
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Switchboard Native")
}

pub(crate) fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn thumbnails_dir() -> PathBuf {
    data_dir().join("Thumbnails")
}

/// Same folder the Electron app uses, so existing clips show up.
pub fn default_clips_dir() -> PathBuf {
    use windows::Win32::UI::Shell::{FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    let videos = unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) }
        .ok()
        .map(|p| {
            let s = unsafe { p.to_string() }.unwrap_or_default();
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _)) };
            PathBuf::from(s)
        })
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Videos"));
    videos.join("Switchboard").join("Clips")
}

// ------------------------------------------------------------- autostart

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "Switchboard Native";

pub fn set_autostart(enabled: bool) -> anyhow::Result<()> {
    use windows::Win32::System::Registry::*;
    use windows::core::HSTRING;
    unsafe {
        let mut key = HKEY::default();
        RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(RUN_KEY), Some(0), KEY_SET_VALUE, &mut key).ok()?;
        let name = HSTRING::from(RUN_VALUE);
        let result = if enabled {
            let exe = std::env::current_exe()?;
            let cmd = format!("\"{}\" --background", exe.display());
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            RegSetValueExW(key, &name, Some(0), REG_SZ, Some(bytes)).ok()
        } else {
            let r = RegDeleteValueW(key, &name);
            if r == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND { Ok(()) } else { r.ok() }
        };
        let _ = RegCloseKey(key);
        Ok(result?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_frame_is_nine_by_sixteen_and_stays_on_screen() {
        let g = VerticalGuide::default();
        // 1440p: the largest frame is the full height, centred.
        assert_eq!(g.frame(2560, 1440), (875, 0, 810, 1440));
        // Portrait display: limited by width.
        let (x, y, w, h) = g.frame(1080, 1920);
        assert_eq!((w, h), (1080, 1920));
        assert_eq!((x, y), (0, 0));
        // Half size, pushed to the right edge and the bottom.
        let g = VerticalGuide { size: 50, horizontal: 100, vertical: 100, ..Default::default() };
        let (x, y, w, h) = g.frame(3840, 2160);
        assert_eq!(w * 16, h * 9);
        assert_eq!((x + w, y + h), (3840, 2160));
        let s = VerticalGuide { size: 0, horizontal: 200, vertical: 255, dim: 99, ..Default::default() }.sanitized();
        assert_eq!((s.size, s.horizontal, s.vertical, s.dim), (25, 100, 100, 80));
    }

    #[test]
    fn sanitize_clamps_untrusted_values() {
        let s = Settings { replay_seconds: 1, fps: 75, resolution: 99_999, ..Default::default() }.sanitized();
        assert_eq!((s.replay_seconds, s.fps, s.resolution), (10, 60, 2160));
        let s = Settings { replay_seconds: 999_999, fps: 1000, ..Default::default() }.sanitized();
        assert_eq!((s.replay_seconds, s.fps), (1200, 144));
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let s: Settings = serde_json::from_str(r#"{"fps": 30}"#).unwrap();
        assert_eq!(s.fps, 30);
        assert_eq!(s.hotkey, Settings::default().hotkey);
        // Profiles saved before the cursor track existed get it on.
        assert!(s.cursor_track && !s.cursor);
        let s: Settings = serde_json::from_str(r#"{"cursor_track": false}"#).unwrap();
        assert!(!s.cursor_track);
        assert!(!s.engine_config().cursor_track);
    }
}
