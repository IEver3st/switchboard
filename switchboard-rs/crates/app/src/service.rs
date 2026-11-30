//! The service thread owns the engine and settings. Everything else (tray,
//! hotkey, UI connections) talks to it through one channel.

use std::collections::HashMap;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use switchboard_capture::{AudioDevices, Engine, SavedClip, foreground_app_name, list_audio_devices, list_displays, process_memory};

use crate::auto::Auto;
use crate::library_index::{CaptureSource, EventMarker, LibraryIndex, clean_title};
use crate::protocol::{Event, ReplayState, Request, ServiceState};
use crate::settings::{Settings, set_autostart};
use crate::tray::MainThread;

pub enum Msg {
    Request { conn: u64, req: Request },
    Connected { conn: u64, out: mpsc::Sender<Event> },
    Disconnected { conn: u64 },
    Hotkey,
    HotkeyResult(Option<String>),
    GuideResult(Option<String>),
    SaveDone(Result<SavedClip, String>),
    /// Auto Capture has work due (event arrived, window ready).
    AutoWake,
    AutoSaved(Box<switchboard_autocapture::SaveRequest>, Result<SavedClip, String>),
    Update(crate::update::UpdatePhase),
    FfmpegChanged,
    DisplaysChanged,
    Suspend,
    Resume,
}

const RETRY_AFTER: Duration = Duration::from_secs(5);
const RETRY_AFTER_DEVICE_LOST: Duration = Duration::from_secs(10);
const MAX_RECOVERIES: u32 = 3;
const RECOVERY_WINDOW_SECS: u64 = 600;
const RECOVERY_DELAYS: [Duration; 3] = [Duration::from_secs(10), Duration::from_secs(30), Duration::from_secs(60)];
const UI_STATUS_INTERVAL: Duration = Duration::from_secs(1);
const HEALTH_INTERVAL: Duration = Duration::from_secs(5);
const APP_FOLLOW_INTERVAL: Duration = Duration::from_secs(1);
const VIDEO_LAG_LIMIT: Duration = Duration::from_secs(12);
const CHAT_APP_CHECK: Duration = Duration::from_secs(5);
const START_AFTER_RESUME: Duration = Duration::from_secs(3);
const START_IF_RESUME_MISSED: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Default)]
pub struct Recovery {
    count: u32,
    window_start: u64,
}

impl Recovery {
    pub fn from_args(args: &[String]) -> Option<Recovery> {
        let raw = args.iter().find_map(|a| a.strip_prefix("--recover="))?;
        let (c, w) = raw.split_once(',')?;
        Some(Recovery { count: c.parse().ok()?, window_start: w.parse().ok()? })
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }

    fn can_auto_restart(&mut self) -> bool {
        let now = Self::now_secs();
        if self.window_start == 0 || now.saturating_sub(self.window_start) >= RECOVERY_WINDOW_SECS {
            self.count = 0;
            self.window_start = now;
        }
        self.count < MAX_RECOVERIES
    }

    fn delay(&self) -> Duration {
        RECOVERY_DELAYS[(self.count as usize).min(RECOVERY_DELAYS.len() - 1)]
    }

    fn next_arg(&self, auto: bool) -> String {
        if !auto {
            return "--recover=0,0".into();
        }
        let now = Self::now_secs();
        let (count, start) = if self.window_start == 0 || now.saturating_sub(self.window_start) >= RECOVERY_WINDOW_SECS {
            (1, now)
        } else {
            (self.count.saturating_add(1), self.window_start)
        };
        format!("--recover={count},{start}")
    }
}

#[derive(Default)]
pub struct Carry {
    pub subscribers: HashMap<u64, mpsc::Sender<Event>>,
    pub ui_child: Option<std::process::Child>,
}

struct Service<'a> {
    settings: Settings,
    engine: Option<Arc<Engine>>,
    replay: ReplayState,
    subscribers: &'a mut HashMap<u64, mpsc::Sender<Event>>,
    hotkey_error: Option<String>,
    guide_error: Option<String>,
    displays: Vec<switchboard_capture::DisplayInfo>,
    index: LibraryIndex,
    /// Game name captured when the save started, for the index entry.
    saving_game: Option<String>,
    audio_devices: AudioDevices,
    codecs: Option<(usize, Vec<switchboard_capture::VideoCodec>)>,
    saving: bool,
    retry_at: Option<Instant>,
    recover_at: Option<Instant>,
    recovery: Recovery,
    chat_check_at: Instant,
    ui_child: &'a mut Option<std::process::Child>,
    tx: mpsc::Sender<Msg>,
    main: MainThread,
    auto: Option<Auto>,
    updater: crate::update::Updater,
}

pub fn run(
    settings: Settings,
    rx: &mpsc::Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
    main: MainThread,
    open_ui: bool,
    recovery: Recovery,
    carry: &mut Carry,
) {
    let mut s = Service {
        settings,
        engine: None,
        replay: ReplayState::Off,
        subscribers: &mut carry.subscribers,
        hotkey_error: None,
        guide_error: None,
        displays: list_displays().unwrap_or_default(),
        index: LibraryIndex::load(),
        saving_game: None,
        audio_devices: AudioDevices::default(),
        codecs: None,
        saving: false,
        retry_at: None,
        recover_at: None,
        recovery,
        chat_check_at: Instant::now() + CHAT_APP_CHECK,
        ui_child: &mut carry.ui_child,
        updater: crate::update::Updater::new(tx.clone()),
        tx,
        main,
        auto: None,
    };
    s.updater.set_automatic(s.settings.auto_update);
    s.ensure_ffmpeg();
    s.sync_auto();
    s.refresh_displays();
    if s.settings.vertical_guide.enabled {
        s.sync_guide();
    }
    if s.settings.replay_enabled {
        s.start_engine();
    }
    if open_ui {
        s.open_ui();
    }
    s.sync_tray();
    let mut next_tick = Instant::now();
    loop {
        let interval = if !s.subscribers.is_empty() {
            Some(UI_STATUS_INTERVAL)
        } else if s.engine.as_ref().is_some_and(|e| e.follows_app()) {
            Some(APP_FOLLOW_INTERVAL)
        } else if s.engine.is_some() || s.retry_at.is_some() || s.recover_at.is_some() || s.auto.is_some() {
            Some(HEALTH_INTERVAL)
        } else {
            None
        };
        let msg = match interval {
            Some(_) => {
                let mut wait = next_tick.saturating_duration_since(Instant::now());
                if let Some(a) = &s.auto {
                    wait = wait.min(a.deadline().saturating_duration_since(Instant::now()));
                }
                match rx.recv_timeout(wait) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => return,
            },
        };
        match msg {
            Some(m) => {
                if !s.handle(m) {
                    return;
                }
            }
            None => {}
        }
        if let Some(d) = interval
            && Instant::now() >= next_tick
        {
            if !s.tick() {
                return;
            }
            next_tick = Instant::now() + d;
        }
        s.auto_step();
    }
}

impl Service<'_> {
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Connected { conn, out } => {
                self.subscribers.insert(conn, out);
            }
            Msg::Disconnected { conn } => {
                self.subscribers.remove(&conn);
            }
            Msg::Hotkey => self.save_clip(),
            Msg::HotkeyResult(err) => {
                self.hotkey_error = err;
                self.broadcast_state();
            }
            Msg::GuideResult(err) => {
                if err.is_some() && self.settings.vertical_guide.enabled {
                    // Keep the confirmed state: the guide is not on screen.
                    self.settings.vertical_guide.enabled = false;
                    let _ = self.settings.save();
                }
                self.guide_error = err;
                self.broadcast_state();
            }
            Msg::SaveDone(result) => {
                self.saving = false;
                match result {
                    Ok(clip) => {
                        if let Some(file) = clip.path.file_name().map(|n| n.to_string_lossy().to_string()) {
                            let entry = self.index.entry(&file);
                            entry.source = CaptureSource::Manual;
                            entry.game = self.saving_game.take();
                            let _ = self.index.save();
                            self.broadcast(Event::LibraryChanged);
                        }
                        if let Some(e) = &clip.cursor_error {
                            // The clip is fine; only its cursor track is missing.
                            self.main.toast(false, "Clip saved without its cursor track".into(), e.clone());
                        } else if self.settings.show_toast {
                            let name = clip.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                            self.main.toast(true, format!("Clip saved \u{b7} {}", seconds_label(clip.seconds)), name);
                        }
                        self.broadcast(Event::ClipSaved { clip });
                    }
                    Err(message) => {
                        self.main.toast(false, "Couldn't save the clip".into(), message.clone());
                        self.broadcast(Event::ClipFailed { message });
                    }
                }
                self.broadcast_state();
            }
            Msg::AutoWake => {}
            Msg::DisplaysChanged => self.follow_display(),
            Msg::Suspend => self.suspend(),
            Msg::Resume => {
                if self.settings.replay_enabled && self.engine.is_none() {
                    if switchboard_capture::encoder_abandoned() {
                        if self.recovery.can_auto_restart() {
                            switchboard_log::log!("resumed from sleep; restarting Switchboard to recover");
                            self.recover_at = Some(Instant::now() + START_AFTER_RESUME);
                        }
                    } else {
                        switchboard_log::log!("resumed from sleep; restarting Instant Replay");
                        self.retry_at = Some(Instant::now() + START_AFTER_RESUME);
                    }
                }
            }
            Msg::AutoSaved(req, result) => self.auto_saved(*req, result),
            Msg::FfmpegChanged => self.broadcast_state(),
            Msg::Update(phase) => {
                if !matches!(phase, crate::update::UpdatePhase::Checking | crate::update::UpdatePhase::Downloading { .. }) {
                    self.updater.status.checked_at_ms = Some(crate::update::now_unix_ms());
                }
                self.updater.status.phase = phase;
                self.broadcast_state();
            }
            Msg::Request { conn, req } => match req {
                Request::Subscribe => {
                    self.follow_display();
                    self.send_state_to(conn)
                }
                Request::SaveClip => self.save_clip(),
                Request::SetReplay { enabled } => {
                    self.settings.replay_enabled = enabled;
                    let _ = self.settings.save();
                    if enabled {
                        if switchboard_capture::encoder_abandoned() && !self.saving && self.restart_service(false) {
                            return false;
                        }
                        self.sync_auto();
                        self.start_engine();
                    } else {
                        self.stop_engine();
                        self.replay = ReplayState::Off;
                        self.sync_auto();
                    }
                    self.sync_tray();
                    self.broadcast_state();
                }
                Request::SetGuide { enabled } => {
                    let mut new = self.settings.clone();
                    new.vertical_guide.enabled = enabled;
                    return self.apply_settings(new);
                }
                Request::ApplySettings { settings } => return self.apply_settings(settings),
                Request::UpdateClip { file, favorite, title } => {
                    // Only plain file names inside the clips folder.
                    let safe = !file.is_empty() && !file.contains(['/', '\\', ':']) && file.ends_with(".mp4");
                    if safe && self.settings.clips_dir().join(&file).exists() {
                        let entry = self.index.entry(&file);
                        if let Some(f) = favorite {
                            entry.favorite = f;
                        }
                        if let Some(t) = title {
                            entry.title = t.as_deref().and_then(clean_title);
                        }
                        let _ = self.index.save();
                        self.broadcast(Event::LibraryChanged);
                    }
                }
                Request::PruneLibrary => {
                    if self.index.prune(&self.settings.clips_dir()) {
                        let _ = self.index.save();
                        self.broadcast(Event::LibraryChanged);
                    }
                }
                Request::RefreshDevices => {
                    self.follow_display();
                    self.audio_devices = list_audio_devices();
                    if self.codecs.as_ref().is_none_or(|c| c.0 != self.settings.display_index) {
                        self.codecs = Some((self.settings.display_index, switchboard_capture::recordable_codecs(self.settings.display_index)));
                    }
                    if let Some(a) = &mut self.auto {
                        a.refresh();
                    }
                    self.broadcast_state();
                }
                Request::SetupProvider { id } => {
                    if let Some(a) = &mut self.auto {
                        match a.setup(&id) {
                            Ok(()) => self.main.toast(true, "Auto Capture is set up".into(), "Restart the game to start sending events.".into()),
                            Err(e) => self.main.toast(false, "Couldn't set up Auto Capture".into(), e),
                        }
                    }
                    self.broadcast_state();
                }
                Request::CheckForUpdates => {
                    self.updater.check_now();
                }
                Request::InstallFfmpeg => self.ensure_ffmpeg(),
                Request::InstallUpdate => {
                    if let Some((_, staged)) = crate::update::staged() {
                        crate::ffmpeg_setup::cancel();
                        self.stop_engine();
                        if let Some(mut a) = self.auto.take() {
                            drop(a.shutdown());
                        }
                        match crate::update::install(&staged, !self.subscribers.is_empty()) {
                            Ok(()) => {
                                self.broadcast(Event::Shutdown);
                                std::thread::sleep(Duration::from_millis(100));
                                self.main.quit();
                                return false;
                            }
                            Err(e) => {
                                self.updater.status.phase = crate::update::UpdatePhase::Failed { message: format!("{e:#}") };
                                // Put capture back as it was.
                                self.sync_auto();
                                if self.settings.replay_enabled {
                                    self.start_engine();
                                }
                                self.broadcast_state();
                            }
                        }
                    }
                }
                Request::RestartService => {
                    if !self.saving && self.restart_service(false) {
                        return false;
                    }
                }
                Request::OpenUi => self.open_ui(),
                Request::Quit => {
                    crate::ffmpeg_setup::cancel();
                    self.stop_engine();
                    if let Some(mut a) = self.auto.take() {
                        drop(a.shutdown());
                    }
                    self.broadcast(Event::Shutdown);
                    // Give UI writers a moment to deliver the shutdown event.
                    std::thread::sleep(Duration::from_millis(100));
                    self.main.quit();
                    return false;
                }
            },
        }
        true
    }

    fn tick(&mut self) -> bool {
        if let Some(engine) = &self.engine {
            let error = engine.status().video_error.or_else(|| {
                (engine.video_lag() > VIDEO_LAG_LIMIT).then(|| "the video encoder stopped responding".to_string())
            });
            if let Some(err) = error {
                switchboard_log::log!("replay failed: {err}");
                self.stop_engine();
                self.record_failure(err);
                self.sync_tray();
            } else {
                engine.follow_app();
                if Instant::now() >= self.chat_check_at {
                    self.chat_check_at = Instant::now() + CHAT_APP_CHECK;
                    engine.follow_chat_app();
                }
            }
        } else if let Some(at) = self.recover_at
            && Instant::now() >= at
            && self.settings.replay_enabled
            && !self.saving
        {
            self.recover_at = None;
            if self.restart_service(true) {
                return false;
            }
            self.replay = ReplayState::Failed {
                message: "AMD's video encoder stopped working; restart Switchboard to record again".into(),
                needs_restart: true,
                restarting: false,
            };
            self.sync_tray();
        } else if let Some(at) = self.retry_at
            && Instant::now() >= at
            && self.settings.replay_enabled
        {
            self.start_engine();
        }
        if !self.subscribers.is_empty() {
            self.broadcast_state();
        }
        true
    }

    fn record_failure(&mut self, err: String) {
        if needs_process_recovery(&err) {
            self.retry_at = None;
            if self.recovery.can_auto_restart() {
                self.recover_at = Some(Instant::now() + self.recovery.delay());
                self.replay = ReplayState::Failed {
                    message: "AMD's video encoder stopped working. Restarting Switchboard to recover".into(),
                    needs_restart: false,
                    restarting: true,
                };
            } else {
                self.recover_at = None;
                self.replay = ReplayState::Failed { message: err, needs_restart: true, restarting: false };
            }
            return;
        }
        self.recover_at = None;
        let delay = if is_device_lost(&err) { RETRY_AFTER_DEVICE_LOST } else { RETRY_AFTER };
        self.replay = ReplayState::Failed { message: err, needs_restart: false, restarting: false };
        self.retry_at = Some(Instant::now() + delay);
    }

    fn restart_service(&mut self, auto: bool) -> bool {
        let Ok(exe) = std::env::current_exe() else { return false };
        let arg = self.recovery.next_arg(auto);
        if auto {
            switchboard_log::log!(
                "restarting Switchboard to recover AMD's video encoder (attempt {}/{})",
                self.recovery.count + 1,
                MAX_RECOVERIES
            );
        } else {
            switchboard_log::log!("restarting Switchboard to recover Instant Replay");
        }
        crate::ffmpeg_setup::cancel();
        self.stop_engine();
        if let Some(mut a) = self.auto.take() {
            drop(a.shutdown());
        }
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--background").arg(&arg);
        if let Err(e) = cmd.spawn() {
            switchboard_log::log!("couldn't restart Switchboard: {e}");
            return false;
        }
        self.broadcast(Event::Restarting);
        std::thread::sleep(Duration::from_millis(100));
        self.main.quit();
        true
    }

    fn start_engine(&mut self) {
        self.stop_engine();
        self.replay = ReplayState::Starting;
        self.refresh_displays();
        self.broadcast_state();
        match Engine::start(&self.settings.engine_config()) {
            Ok(engine) => {
                self.engine = Some(Arc::new(engine));
                self.replay = ReplayState::Running;
                self.retry_at = None;
                self.recover_at = None;
                if let Some(a) = &mut self.auto {
                    a.capture_started(self.settings.replay_seconds);
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                switchboard_log::log!("replay couldn't start: {msg}");
                self.record_failure(msg);
            }
        }
        self.sync_tray();
        self.broadcast_state();
    }

    fn stop_engine(&mut self) {
        if let (Some(a), Some(engine)) = (&mut self.auto, self.engine.clone()) {
            for req in a.capture_stopping() {
                let result = self.save_auto_window(&engine, &req);
                self.auto_saved(req, result);
            }
        }
        self.engine = None;
        self.retry_at = None;
        self.recover_at = None;
    }

    fn suspend(&mut self) {
        let Some(engine) = self.engine.take() else { return };
        switchboard_log::log!("the PC is going to sleep; stopping Instant Replay");
        if let Some(a) = &mut self.auto {
            for req in a.capture_stopping() {
                let (engine, tx, dir) = (engine.clone(), self.tx.clone(), self.settings.clips_dir());
                std::thread::spawn(move || {
                    let result = guarded(|| save_window(&engine, &req, &dir));
                    let _ = tx.send(Msg::AutoSaved(Box::new(req), result));
                });
            }
        }
        drop(engine);
        self.replay = ReplayState::Starting;
        self.retry_at = Some(Instant::now() + START_IF_RESUME_MISSED);
        self.sync_tray();
        self.broadcast_state();
    }

    fn save_clip(&mut self) {
        let Some(engine) = self.engine.clone() else {
            let message = "Instant Replay is off. Turn it on to save clips.".to_string();
            self.main.toast(false, "Nothing to save".into(), message.clone());
            self.broadcast(Event::ClipFailed { message });
            return;
        };
        if self.saving {
            return;
        }
        self.saving = true;
        self.broadcast_state();
        let seconds = self.settings.replay_seconds;
        let dir = self.settings.clips_dir();
        let name = self.settings.capture_app.as_ref().map_or_else(foreground_app_name, |a| a.name.clone());
        self.saving_game = Some(name.clone());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = guarded(|| {
                let result = engine.save(seconds, &dir, &name).map_err(|e| format!("{e:#}"));
                if let Ok(clip) = &result {
                    save_thumbnail(&engine, &clip.path);
                }
                result
            });
            if let Err(e) = &result {
                switchboard_log::log!("save failed: {e}");
            }
            let _ = tx.send(Msg::SaveDone(result));
        });
    }

    fn refresh_displays(&mut self) {
        self.displays = list_displays().unwrap_or_default();
        if self.displays.is_empty() {
            return;
        }
        let before = (self.settings.display_index, self.settings.display_id.clone(), self.settings.vertical_guide.clone());
        let s = &mut self.settings;
        let chosen = match s.display_id.as_deref() {
            Some("") => self.displays.get(s.display_index).filter(|d| !d.id.is_empty()),
            Some(id) => self.displays.iter().find(|d| d.id == id),
            None => {
                let mut legacy: Vec<&switchboard_capture::DisplayInfo> = self.displays.iter().collect();
                legacy.sort_by_key(|d| (!d.primary, d.device_name.clone()));
                let Some(chosen) = legacy.get(s.display_index).copied() else { return };
                if let Some(guide) = s.vertical_guide.display_index {
                    s.vertical_guide.display_index = legacy.get(guide).map(|d| d.index);
                }
                Some(chosen)
            }
        };
        if let Some(chosen) = chosen {
            s.display_index = chosen.index;
            s.display_id = Some(chosen.id.clone());
        }
        let g = &mut s.vertical_guide;
        match (g.display_index, g.display_id.as_deref()) {
            (None, _) => g.display_id = None,
            (Some(_), Some(id)) if !id.is_empty() => {
                if let Some(d) = self.displays.iter().find(|d| d.id == id) {
                    g.display_index = Some(d.index);
                }
            }
            (Some(i), _) => g.display_id = self.displays.get(i).map(|d| d.id.clone()),
        }
        let changed = before != (s.display_index, s.display_id.clone(), s.vertical_guide.clone());
        if changed {
            let _ = s.save();
        }
        if changed || self.settings.vertical_guide.enabled {
            self.push_guide();
        }
        if changed {
            self.broadcast_state();
        }
    }

    fn follow_display(&mut self) {
        self.refresh_displays();
        let Some(wanted) = self.settings.display_id.clone().filter(|id| !id.is_empty()) else { return };
        let present = self.displays.iter().any(|d| d.id == wanted);
        let recording = self.engine.as_ref().map(|e| e.info.display_id.clone());
        if present && recording.is_some_and(|r| r != wanted) {
            self.start_engine();
        }
    }

    fn apply_settings(&mut self, new: Settings) -> bool {
        let mut new = new.sanitized();
        new.display_id = match self.displays.get(new.display_index) {
            Some(d) if new.display_index != self.settings.display_index => Some(d.id.clone()),
            _ => self.settings.display_id.clone(),
        };
        let old_guide = &self.settings.vertical_guide;
        new.vertical_guide.display_id = match new.vertical_guide.display_index {
            None => None,
            Some(i) if Some(i) != old_guide.display_index => self.displays.get(i).map(|d| d.id.clone()),
            Some(_) => old_guide.display_id.clone(),
        };
        let restart = new.engine_key() != self.settings.engine_key();
        let hotkey_changed = new.hotkey != self.settings.hotkey;
        let autostart_changed = new.start_with_windows != self.settings.start_with_windows;
        let replay_changed = new.replay_enabled != self.settings.replay_enabled;
        let guide_changed =
            new.vertical_guide != self.settings.vertical_guide || new.display_index != self.settings.display_index;
        self.settings = new;
        if guide_changed {
            self.sync_guide();
        }
        let _ = self.settings.save();
        self.updater.set_automatic(self.settings.auto_update);
        self.sync_auto();
        if autostart_changed
            && let Err(e) = set_autostart(self.settings.start_with_windows) {
                switchboard_log::log!("autostart: {e:#}");
            }
        if hotkey_changed {
            self.main.set_hotkey(self.settings.hotkey.clone());
        }
        if self.settings.replay_enabled && switchboard_capture::encoder_abandoned() && !self.saving && self.restart_service(false) {
            return false;
        }
        if self.settings.replay_enabled && (restart || replay_changed || self.engine.is_none()) {
            self.start_engine();
        } else if !self.settings.replay_enabled {
            self.stop_engine();
            self.replay = ReplayState::Off;
        }
        self.sync_tray();
        self.broadcast_state();
        true
    }

    fn open_ui(&mut self) {
        let alive = self.ui_child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
        if alive {
            self.broadcast(Event::Focus);
            return;
        }
        match std::env::current_exe().and_then(|exe| std::process::Command::new(exe).arg("--ui").spawn()) {
            Ok(child) => *self.ui_child = Some(child),
            Err(e) => switchboard_log::log!("could not open the window: {e}"),
        }
    }

    fn state(&self) -> ServiceState {
        ServiceState {
            settings: self.settings.clone(),
            replay: self.replay.clone(),
            info: self.engine.as_ref().map(|e| e.live_info()),
            status: self.engine.as_ref().map(|e| e.status()),
            displays: self.displays.clone(),
            audio_devices: self.audio_devices.clone(),
            codecs: self.codecs.as_ref().map(|c| c.1.clone()).unwrap_or_default(),
            auto: self.auto.as_ref().map(Auto::status),
            hotkey_error: self.hotkey_error.clone(),
            guide_error: self.guide_error.clone(),
            saving: self.saving,
            service_memory: process_memory().0,
            build: crate::protocol::BUILD.to_string(),
            update: self.updater.status.clone(),
            ffmpeg: crate::ffmpeg_setup::state(),
        }
    }

    fn ensure_ffmpeg(&self) {
        let tx = self.tx.clone();
        crate::ffmpeg_setup::ensure(move || {
            let _ = tx.send(Msg::FfmpegChanged);
        });
    }

    fn send_state_to(&mut self, conn: u64) {
        let state = Event::State { state: Box::new(self.state()) };
        if let Some(tx) = self.subscribers.get(&conn) {
            let _ = tx.send(state);
        }
    }

    fn broadcast_state(&mut self) {
        if self.subscribers.is_empty() {
            return;
        }
        self.broadcast(Event::State { state: Box::new(self.state()) });
    }

    fn broadcast(&mut self, event: Event) {
        self.subscribers.retain(|_, tx| tx.send(event.clone()).is_ok());
    }

    /// Creates or drops the Auto Capture host to match settings.
    fn sync_auto(&mut self) {
        let a = &self.settings.auto_capture;
        // Auto Capture saves from the replay ring, so with replay off it has
        // nothing to do: no game checks, no mic levels.
        let wanted = self.settings.replay_enabled && (a.enabled || a.reaction_clipping.enabled);
        match (&mut self.auto, wanted) {
            (Some(host), true) => host.set_settings(a.clone()),
            (None, true) => {
                let mut host = Auto::new(a.clone(), self.tx.clone());
                host.set_reaction_saved_at(self.newest_reaction());
                if self.engine.is_some() {
                    host.capture_started(self.settings.replay_seconds);
                }
                self.auto = Some(host);
            }
            (Some(_), false) => {
                if let Some(mut host) = self.auto.take() {
                    let pending = host.shutdown();
                    if let Some(engine) = self.engine.clone() {
                        for req in pending {
                            let _ = self.save_auto_window(&engine, &req);
                        }
                    }
                }
            }
            (None, false) => {}
        }
    }

    /// Restores the reaction cooldown from the newest saved reaction clip.
    fn newest_reaction(&self) -> Option<std::time::SystemTime> {
        let dir = self.settings.clips_dir();
        self.index
            .clips
            .iter()
            .filter(|(_, m)| m.source == CaptureSource::Auto && m.events.iter().any(|e| e.label == "Reaction"))
            .filter_map(|(f, _)| std::fs::metadata(dir.join(f)).and_then(|m| m.modified()).ok())
            .max()
    }

    fn auto_step(&mut self) {
        let Some(a) = &mut self.auto else { return };
        let engine = self.engine.clone();
        let requests = a.step(engine.as_deref());
        for req in requests {
            match engine.clone() {
                Some(engine) => {
                    let tx = self.tx.clone();
                    let svc_dir = self.settings.clips_dir();
                    std::thread::spawn(move || {
                        let result = guarded(|| save_window(&engine, &req, &svc_dir));
                        let _ = tx.send(Msg::AutoSaved(Box::new(req), result));
                    });
                }
                None => {
                    if let Some(a) = &mut self.auto {
                        a.record(&req, Err("Instant Replay is off".into()));
                    }
                }
            }
        }
    }

    fn save_auto_window(&self, engine: &Engine, req: &switchboard_autocapture::SaveRequest) -> Result<SavedClip, String> {
        save_window(engine, req, &self.settings.clips_dir())
    }

    fn auto_saved(&mut self, req: switchboard_autocapture::SaveRequest, result: Result<SavedClip, String>) {
        match &result {
            Ok(clip) => {
                if let Some(e) = &clip.cursor_error {
                    switchboard_log::log!("auto capture cursor track not saved: {e}");
                }
                if let Some(file) = clip.path.file_name().map(|n| n.to_string_lossy().to_string()) {
                    let markers = req.markers_for(clip.started_unix_ms, (clip.seconds * 1000.0) as u64);
                    let entry = self.index.entry(&file);
                    entry.source = CaptureSource::Auto;
                    entry.game = Some(req.game_name.clone());
                    entry.title = clean_title(&req.title);
                    entry.events = markers
                        .iter()
                        .map(|m| EventMarker {
                            kind: m.event_type.as_str().to_string(),
                            label: m.label.clone().unwrap_or_else(|| m.event_type.label().to_string()),
                            offset_ms: m.offset_ms as i64,
                        })
                        .collect();
                    let _ = self.index.save();
                    self.broadcast(Event::LibraryChanged);
                }
                if self.settings.auto_capture.notify_when_saved {
                    self.main.toast(true, format!("Auto Capture saved \u{b7} {}", seconds_label(clip.seconds)), req.title.clone());
                }
                self.broadcast(Event::ClipSaved { clip: clip.clone() });
            }
            Err(e) => switchboard_log::log!("auto capture save failed: {e}"),
        }
        if let Some(a) = &mut self.auto {
            a.record(&req, result.map(|_| ()));
        }
        self.broadcast_state();
    }

    /// Sends the guide settings, with the display they apply to, to the tray thread.
    fn sync_guide(&mut self) {
        if self.settings.vertical_guide.enabled {
            self.guide_error = None;
        }
        let index = self.settings.vertical_guide.display_index.unwrap_or(self.settings.display_index);
        if self.displays.get(index).is_none() {
            self.refresh_displays();
        }
        self.push_guide();
    }

    fn push_guide(&self) {
        let index = self.settings.vertical_guide.display_index.unwrap_or(self.settings.display_index);
        let device = self.displays.get(index).map(|d| d.device_name.clone());
        self.main.set_guide(self.settings.vertical_guide.clone(), device);
    }

    fn sync_tray(&self) {
        let replay_on = matches!(self.replay, ReplayState::Running | ReplayState::Starting);
        let tooltip = match &self.replay {
            ReplayState::Running => match self.engine.as_ref().and_then(|e| e.status().app).filter(|a| !a.recording) {
                Some(app) => format!("Switchboard \u{b7} waiting for {}", app.name),
                None => format!("Switchboard \u{b7} Instant Replay on ({})", self.settings.hotkey),
            },
            ReplayState::Starting => "Switchboard \u{b7} starting Instant Replay".into(),
            ReplayState::Off => "Switchboard \u{b7} Instant Replay off".into(),
            ReplayState::Failed { restarting: true, .. } => "Switchboard \u{b7} restarting Instant Replay".into(),
            ReplayState::Failed { .. } => "Switchboard \u{b7} Instant Replay failed".into(),
        };
        self.main.update_tray(replay_on, tooltip, self.settings.hotkey.clone());
    }
}

fn is_device_lost(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("0x887a0005")
        || lower.contains("0x887a0006")
        || lower.contains("0x887a0007")
        || lower.contains("0x887a0020")
        || lower.contains("gpu reset")
}

fn needs_process_recovery(err: &str) -> bool {
    switchboard_capture::encoder_abandoned()
        || (switchboard_capture::encoder_abandoned_count() > 0 && is_device_lost(err))
}

fn guarded(save: impl FnOnce() -> Result<SavedClip, String>) -> Result<SavedClip, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(save))
        .unwrap_or_else(|_| Err("Switchboard ran into a problem while saving. Details are in Settings > Diagnostics".into()))
}

pub fn seconds_label(s: f32) -> String {
    let s = s.round() as u32;
    format!("{}:{:02}", s / 60, s % 60)
}

/// Saves an Auto Capture window: wall-clock times map onto the capture clock.
fn save_window(engine: &Engine, req: &switchboard_autocapture::SaveRequest, dir: &std::path::Path) -> Result<SavedClip, String> {
    use switchboard_capture::clock::system_to_hns;
    let clip = engine
        .save_range(system_to_hns(req.start_time()), system_to_hns(req.end_time()), dir, &req.game_name)
        .map_err(|e| format!("{e:#}"))?;
    save_thumbnail(engine, &clip.path);
    Ok(clip)
}

/// The clip's thumbnail from the frame on screen as the save finishes,
/// scaled on the GPU (~5 ms), so the library never decodes a new clip.
/// A failure only means the window decodes it later.
fn save_thumbnail(engine: &Engine, clip: &std::path::Path) {
    use crate::ui::library::{THUMB_H, THUMB_W};
    if let Ok(rgba) = engine.snapshot_rgba(THUMB_W as u32, THUMB_H as u32) {
        let _ = crate::ui::thumbs::store(clip, &rgba);
    }
}
