//! Messages between the tray service and the UI process (JSON lines over a
//! local named pipe).

use serde::{Deserialize, Serialize};
use switchboard_capture::{AudioDevices, DisplayInfo, EngineInfo, EngineStatus, SavedClip};

use crate::library_index::EventMarker;
use crate::settings::Settings;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Request {
    Subscribe,
    SaveClip,
    SetReplay { enabled: bool },
    SetSession { enabled: bool },
    MarkMoment,
    SetMoments { file: String, events: Vec<EventMarker> },
    CutClip { file: String, from_ms: i64, to_ms: i64, title: Option<String> },
    CondenseSession { file: String, parts: Vec<SessionPart> },
    /// Turn the on-screen 9:16 framing guide on or off.
    SetGuide { enabled: bool },
    ApplySettings { settings: Settings },
    /// Re-enumerate displays and audio devices (sent when Settings opens).
    RefreshDevices,
    /// Change a clip's favorite flag and/or title (`Some(None)` restores the default title).
    UpdateClip { file: String, favorite: Option<bool>, title: Option<Option<String>> },
    /// Forget index entries for clips that no longer exist.
    PruneLibrary,
    /// Install a game's Auto Capture integration (e.g. the CS2 config file).
    SetupProvider { id: String },
    CheckForUpdates,
    /// Restart into the downloaded version.
    InstallUpdate,
    InstallFfmpeg,
    RestartService,
    OpenUi,
    Quit,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionPart {
    pub from_ms: i64,
    pub to_ms: i64,
    pub title: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CondensedPart {
    pub from_ms: i64,
    pub file: String,
    pub lead_ms: i64,
    pub seconds: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state")]
pub enum ReplayState {
    Off,
    Starting,
    Running,
    Failed {
        message: String,
        #[serde(default)]
        needs_restart: bool,
        #[serde(default)]
        restarting: bool,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state")]
pub enum FfmpegState {
    #[default]
    Checking,
    Ready,
    Downloading { permille: u32 },
    Failed { message: String },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionState {
    pub seconds: f64,
    pub bytes: u64,
    pub moments: u32,
    pub free_bytes: u64,
    pub finishing: bool,
    pub waiting: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceState {
    pub settings: Settings,
    pub replay: ReplayState,
    pub info: Option<EngineInfo>,
    pub status: Option<EngineStatus>,
    pub displays: Vec<DisplayInfo>,
    #[serde(default)]
    pub audio_devices: AudioDevices,
    #[serde(default)]
    pub codecs: Vec<switchboard_capture::VideoCodec>,
    /// Present while Auto Capture or reaction clipping is on.
    #[serde(default)]
    pub auto: Option<crate::auto::AutoStatus>,
    pub hotkey_error: Option<String>,
    #[serde(default)]
    pub record_hotkey_error: Option<String>,
    #[serde(default)]
    pub session: Option<SessionState>,
    #[serde(default)]
    pub session_hourly: Option<u64>,
    #[serde(default)]
    pub voice_downloading: Option<u8>,
    #[serde(default)]
    pub voice_problem: Option<String>,
    /// Why the framing guide couldn't be shown, if it couldn't.
    #[serde(default)]
    pub guide_error: Option<String>,
    pub saving: bool,
    /// Private bytes of the tray/engine process.
    pub service_memory: u64,
    #[serde(default)]
    pub update: crate::update::UpdateStatus,
    #[serde(default)]
    pub ffmpeg: FfmpegState,
    /// The service's build; empty from builds before this field existed.
    #[serde(default)]
    pub build: String,
}

/// This executable's build identity.
pub const BUILD: &str = env!("SWITCHBOARD_BUILD");

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    State { state: Box<ServiceState> },
    ClipSaved { clip: SavedClip },
    ClipFailed { message: String },
    SessionCondensed { file: String, parts: Vec<CondensedPart>, problem: Option<String> },
    /// library.json changed; reload it.
    LibraryChanged,
    Focus,
    Restarting,
    Shutdown,
}
