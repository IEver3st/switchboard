//! The service thread owns the engine and settings. Everything else (tray,
//! hotkey, UI connections) talks to it through one channel.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use switchboard_capture::{
    AudioDevices, Engine, FinishedSession, SavedClip, SessionEnd, SessionRecorder, app_open, app_running, foreground_app_name, list_audio_devices, list_displays,
    process_memory, session,
};

use crate::voice::{Listener, Status};
use crate::auto::Auto;
use crate::library_index::{CaptureSource, EventMarker, LibraryIndex, clean_title};
use crate::protocol::{CondensedPart, Event, ReplayState, Request, ServiceState, SessionPart, SessionState};
use crate::settings::{Settings, data_dir, set_autostart};
use crate::tray::{MainThread, Shortcuts, TrayState};

pub enum Msg {
    Request { conn: u64, req: Request },
    Connected { conn: u64, out: mpsc::Sender<Event> },
    Disconnected { conn: u64 },
    Hotkey,
    RecordHotkey,
    HotkeyResult { save: Option<String>, record: Option<String> },
    SessionChanged,
    SessionsRecovered { finished: Vec<FinishedSession>, unfinished: Vec<PathBuf>, unreadable: Option<PathBuf> },
    ForegroundChanged,
    Condensed { file: String, game: Option<String>, parts: Vec<(CondensedPart, Option<String>)>, problem: Option<String> },
    CutDone { result: Result<SavedClip, String>, game: Option<String>, title: Option<String> },
    GuideResult(Option<String>),
    SaveDone(Result<SavedClip, String>),
    /// Auto Capture has work due (event arrived, window ready).
    AutoWake,
    AutoSaved(Box<switchboard_autocapture::SaveRequest>, Result<SavedClip, String>),
    Update(crate::update::UpdatePhase),
    FfmpegChanged,
    VoiceHeard,
    VoiceChanged,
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
const RECORD_APP_GONE: Duration = Duration::from_secs(12);
const LONGEST_WAIT_FOR_SAVES: Duration = Duration::from_secs(15);
static ONE_CUT_AT_A_TIME: Mutex<()> = Mutex::new(());

const RECORD_ARG: &str = "--record";
const RECORD_APP_ARG: &str = "--record-app=";
const MAX_MOMENTS: usize = 2000;

#[derive(Clone, Default)]
pub struct Recovery {
    count: u32,
    window_start: u64,
    record: bool,
    record_app: Option<String>,
}

impl Recovery {
    pub fn from_args(args: &[String]) -> Option<Recovery> {
        let raw = args.iter().find_map(|a| a.strip_prefix("--recover="))?;
        let (c, w) = raw.split_once(',')?;
        Some(Recovery { count: c.parse().ok()?, window_start: w.parse().ok()?, record: args.iter().any(|a| a == RECORD_ARG), record_app: args.iter().find_map(|a| a.strip_prefix(RECORD_APP_ARG)).map(String::from) })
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
    recording: bool,
    auto_record: Option<AutoRecord>,
    session_ends: Arc<Mutex<Vec<SessionEnd>>>,
}

struct Session {
    recorder: SessionRecorder,
    finishing: bool,
    games: HashMap<String, u32>,
    again: bool,
}

pub struct AutoRecord {
    key: String,
    gone_since: Option<Instant>,
}

impl AutoRecord {
    fn new(key: String) -> AutoRecord {
        AutoRecord { key, gone_since: None }
    }
}

struct Service<'a> {
    settings: Settings,
    engine: Option<Arc<Engine>>,
    session_engine: Option<Arc<Engine>>,
    auto_record: &'a mut Option<AutoRecord>,
    declined_apps: BTreeSet<String>,
    replay: ReplayState,
    subscribers: &'a mut HashMap<u64, mpsc::Sender<Event>>,
    hotkey_error: Option<String>,
    record_hotkey_error: Option<String>,
    session: Option<Session>,
    session_ends: Arc<Mutex<Vec<SessionEnd>>>,
    finished_games: HashMap<String, u32>,
    recording: &'a mut bool,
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
    voice: Option<Listener>,
    start_problem: Option<String>,
    saves: Arc<()>,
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
    if let Some(key) = recovery.record_app.clone() {
        carry.auto_record = Some(AutoRecord::new(key));
    }
    let resume = carry.recording || recovery.record;
    let mut s = Service {
        settings,
        engine: None,
        session_engine: None,
        auto_record: &mut carry.auto_record,
        declined_apps: BTreeSet::new(),
        replay: ReplayState::Off,
        subscribers: &mut carry.subscribers,
        hotkey_error: None,
        record_hotkey_error: None,
        session: None,
        session_ends: carry.session_ends.clone(),
        finished_games: HashMap::new(),
        recording: &mut carry.recording,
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
        voice: None,
        start_problem: None,
        saves: Arc::new(()),
    };
    s.updater.set_automatic(s.settings.auto_update);
    s.ensure_ffmpeg();
    s.sync_auto();
    s.refresh_displays();
    if s.settings.vertical_guide.enabled {
        s.sync_guide();
    }
    let resumed_app = s.auto_record.take();
    s.take_session_ends();
    s.recover_sessions();
    if resume {
        s.start_session(false);
        *s.auto_record = resumed_app.filter(|_| s.recording_now());
    }
    if s.settings.replay_enabled && s.engine.is_none() {
        s.start_engine();
    }
    s.main.watch_foreground(!s.settings.record_apps.is_empty());
    s.look_for_record_app();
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
        } else if s.engine.is_some() || s.session_engine.is_some() || s.retry_at.is_some() || s.recover_at.is_some() || s.auto.is_some() || s.auto_record.is_some() {
            Some(HEALTH_INTERVAL)
        } else {
            None
        };
        let msg = match interval {
            Some(interval) => {
                next_tick = next_tick.min(Instant::now() + interval);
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
        s.sync_voice();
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
            Msg::RecordHotkey => self.toggle_session(),
            Msg::ForegroundChanged => self.foreground_changed(),
            Msg::HotkeyResult { save, record } => {
                self.hotkey_error = save;
                self.record_hotkey_error = record;
                self.broadcast_state();
            }
            Msg::SessionChanged => self.take_session_ends(),
            Msg::SessionsRecovered { finished, unfinished, unreadable } => {
                let live = self.recording_now().then(|| self.settings.clips_dir());
                save_session_folders(unfinished.iter().cloned().chain(live).collect());
                if let Some(dir) = unfinished.first() {
                    let text = format!("It's kept in {}. Switchboard tries again the next time it starts.", dir.display());
                    self.main.toast(false, "Couldn't recover a session".into(), text);
                }
                if let Some(dir) = unreadable {
                    self.main.toast(false, "A session was too damaged to recover".into(), format!("What was recorded is kept in {}.", dir.display()));
                }
                for s in &finished {
                    self.main.toast(true, format!("Session recovered \u{b7} {}", seconds_label(s.clip.seconds)), file_name(&s.clip.path));
                    self.register_session(s, None);
                }
            }
            Msg::CutDone { result, game, title } => {
                match result {
                    Ok(clip) => {
                        let entry = self.index.entry(&file_name(&clip.path));
                        entry.game = game;
                        entry.title = title.as_deref().and_then(clean_title);
                        let _ = self.index.save();
                        self.broadcast(Event::LibraryChanged);
                        self.broadcast(Event::ClipSaved { clip });
                    }
                    Err(message) => self.broadcast(Event::ClipFailed { message: format!("Couldn't save that part: {message}") }),
                }
            }
            Msg::Condensed { file, game, parts, problem } => {
                for (part, title) in &parts {
                    let entry = self.index.entry(&part.file);
                    entry.game = game.clone();
                    entry.title = title.as_deref().and_then(clean_title);
                }
                let _ = self.index.save();
                self.broadcast(Event::LibraryChanged);
                self.broadcast(Event::SessionCondensed { file, parts: parts.into_iter().map(|p| p.0).collect(), problem });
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
                        self.glow();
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
                if self.capture_wanted() && self.engine.is_none() {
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
            Msg::FfmpegChanged | Msg::VoiceChanged => self.broadcast_state(),
            Msg::VoiceHeard if self.voice.is_some() => {
                switchboard_log::log!("voice: heard the phrase");
                self.save_clip();
            }
            Msg::VoiceHeard => {}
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
                        self.replay_switched();
                        if self.engine.is_none() {
                            self.start_main_engine();
                        }
                    } else {
                        self.release_capture();
                        self.sync_auto();
                        self.replay_switched();
                    }
                    self.sync_tray();
                    self.broadcast_state();
                }
                Request::SetSession { enabled } => {
                    if let Some(s) = self.session.as_mut().filter(|s| s.finishing) {
                        s.again = enabled;
                    } else if enabled != self.recording_now() {
                        self.toggle_session();
                    } else {
                        self.sync_tray();
                    }
                }
                Request::MarkMoment => self.mark_moment(),
                Request::SetMoments { file, mut events } => {
                    if self.in_library(&file) {
                        events.truncate(MAX_MOMENTS);
                        for e in &mut events {
                            e.label = clean_title(&e.label).unwrap_or_else(|| "Moment".into());
                            e.offset_ms = e.offset_ms.max(0);
                        }
                        events.sort_by_key(|e| e.offset_ms);
                        self.index.entry(&file).events = events;
                        let _ = self.index.save();
                        self.broadcast(Event::LibraryChanged);
                    }
                }
                Request::CutClip { file, from_ms, to_ms, title } => {
                    if self.in_library(&file) {
                        let game = self.index.get(&file).and_then(|m| m.game.clone());
                        let dir = self.settings.clips_dir();
                        let (tx, save) = (self.tx.clone(), self.saves.clone());
                        std::thread::spawn(move || {
                            let _save = save;
                            let _turn = ONE_CUT_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
                            let source = dir.join(&file);
                            let name = game.clone().unwrap_or_else(|| crate::ui::library::game_of(&source));
                            let result = guarded(|| session::cut(&source, from_ms, to_ms, &dir, &name).map(|c| c.clip).map_err(|e| format!("{e:#}")));
                            let _ = tx.send(Msg::CutDone { result, game, title });
                        });
                    }
                }
                Request::CondenseSession { file, parts } => {
                    if self.in_library(&file) {
                        let game = self.index.get(&file).and_then(|m| m.game.clone());
                        let (dir, tx, save) = (self.settings.clips_dir(), self.tx.clone(), self.saves.clone());
                        std::thread::spawn(move || {
                            let _save = save;
                            let _turn = ONE_CUT_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
                            let name = game.clone().unwrap_or_else(|| crate::ui::library::game_of(&dir.join(&file)));
                            let (parts, problem) = condense(&dir, &file, &name, parts);
                            let _ = tx.send(Msg::Condensed { file, game, parts, problem });
                        });
                    }
                }
                Request::SetGuide { enabled } => {
                    let mut new = self.settings.clone();
                    new.vertical_guide.enabled = enabled;
                    return self.apply_settings(new);
                }
                Request::ApplySettings { settings } => return self.apply_settings(settings),
                Request::UpdateClip { file, favorite, title } => {
                    if self.in_library(&file) {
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
                            Err(e) => {
                                self.broadcast(Event::ClipFailed { message: format!("Couldn't set up Auto Capture: {e}") });
                                self.main.toast(false, "Couldn't set up Auto Capture".into(), e);
                            }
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
                        self.wait_for_saves();
                        let recording = self.recording_now();
                        self.finish_session();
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
                                if recording {
                                    self.start_session(false);
                                } else if self.settings.replay_enabled {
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
                    self.wait_for_saves();
                    self.finish_session();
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
        if self.settings.capture_app.is_none()
            && let Some(s) = self.session.as_mut().filter(|s| !s.finishing)
        {
            let name = foreground_app_name();
            if name != "Desktop" {
                *s.games.entry(name).or_default() += 1;
            }
        }
        self.check_record_app();
        self.check_session_engine();
        self.follow_apps();
        if let Some(engine) = &self.engine {
            if let Some(err) = engine_trouble(engine) {
                switchboard_log::log!("replay failed: {err}");
                if self.session_engine.is_some() && !needs_process_recovery(&err) {
                    self.stop_main_engine();
                } else {
                    self.stop_engine();
                }
                self.record_failure(err);
                self.sync_tray();
            }
        } else if let Some(at) = self.recover_at
            && Instant::now() >= at
            && self.capture_wanted()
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
            && self.capture_wanted()
        {
            if self.session_engine.is_some() {
                self.start_main_engine();
            } else {
                self.start_engine();
            }
        }
        if !self.subscribers.is_empty() {
            self.broadcast_state();
        }
        true
    }

    fn follow_apps(&mut self) {
        let check_chat = Instant::now() >= self.chat_check_at;
        if check_chat {
            self.chat_check_at = Instant::now() + CHAT_APP_CHECK;
        }
        for e in [&self.engine, &self.session_engine].into_iter().flatten() {
            e.follow_app();
            if check_chat {
                e.follow_chat_app();
            }
        }
    }

    fn wait_for_saves(&self) {
        let deadline = Instant::now() + LONGEST_WAIT_FOR_SAVES;
        while Arc::strong_count(&self.saves) > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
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
        let message = if is_driver_missing(&err) { "The graphics driver isn't available. That's normal while it updates".into() } else { err };
        self.replay = ReplayState::Failed { message, needs_restart: false, restarting: false };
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
        let recording = self.recording_now();
        let app = self.auto_record.take().map(|a| a.key);
        self.finish_session();
        self.stop_engine();
        if let Some(mut a) = self.auto.take() {
            drop(a.shutdown());
        }
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("--background").arg(&arg);
        if recording {
            cmd.arg(RECORD_ARG);
            cmd.args(app.map(|key| format!("{RECORD_APP_ARG}{key}")));
        }
        if let Err(e) = cmd.spawn() {
            switchboard_log::log!("couldn't restart Switchboard: {e}");
            if recording {
                let message = "Switchboard couldn't restart. What was recorded so far is saved.".to_string();
                self.main.toast(false, "Recording stopped".into(), message.clone());
                self.broadcast(Event::ClipFailed { message: format!("Recording stopped: {message}") });
            }
            return false;
        }
        self.broadcast(Event::Restarting);
        std::thread::sleep(Duration::from_millis(100));
        self.main.quit();
        true
    }

    fn start_engine(&mut self) {
        self.stop_engine();
        self.start_main_engine();
    }

    fn wants_session_engine(&self) -> bool {
        self.recording_now() && self.settings.replay_enabled && self.settings.session_needs_own_engine()
    }

    fn start_session_engine(&mut self) {
        if self.session_engine.is_some() || !self.wants_session_engine() {
            return;
        }
        match Engine::start(&self.settings.session_config()) {
            Ok(engine) => self.session_engine = Some(Arc::new(engine)),
            Err(e) => switchboard_log::log!("session: a second encoder couldn't start, so the session uses the replay's video: {e:#}"),
        }
    }

    fn replay_switched(&mut self) {
        if !self.recording_now() || !self.settings.session_needs_own_engine() {
            return;
        }
        if self.settings.replay_enabled {
            if self.session_engine.is_none() {
                self.session_engine = self.engine.take();
            }
        } else if let Some(own) = self.session_engine.take() {
            self.engine = Some(own);
        }
    }

    fn start_main_engine(&mut self) {
        if self.start_problem.is_none() {
            self.replay = ReplayState::Starting;
        }
        self.refresh_displays();
        self.broadcast_state();
        let config = if self.settings.replay_enabled { self.settings.engine_config() } else { self.settings.session_config() };
        match Engine::start(&config) {
            Ok(engine) => {
                self.engine = Some(Arc::new(engine));
                self.replay = ReplayState::Running;
                self.start_problem = None;
                self.retry_at = None;
                self.recover_at = None;
                if let Some(a) = &mut self.auto {
                    a.capture_started(self.settings.replay_seconds);
                }
                if self.session_engine.is_none() {
                    self.start_session_engine();
                    self.attach_session();
                }
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if self.start_problem.as_ref() != Some(&msg) {
                    switchboard_log::log!("replay couldn't start: {msg}");
                }
                self.start_problem = Some(msg.clone());
                self.record_failure(msg);
            }
        }
        self.sync_tray();
        self.broadcast_state();
    }

    fn check_session_engine(&mut self) {
        let Some(err) = self.session_engine.as_ref().and_then(engine_trouble) else { return };
        switchboard_log::log!("session: its own encoder failed: {err}");
        if needs_process_recovery(&err) {
            self.stop_engine();
            self.record_failure(err);
            self.sync_tray();
            return;
        }
        self.detach_session();
        self.session_engine = None;
        self.attach_session();
    }

    fn stop_main_engine(&mut self) {
        if let (Some(a), Some(engine)) = (&mut self.auto, self.engine.clone()) {
            for req in a.capture_stopping() {
                let result = self.save_auto_window(&engine, &req);
                self.auto_saved(req, result);
            }
        }
        self.engine = None;
    }

    fn stop_engine(&mut self) {
        self.detach_session();
        self.stop_main_engine();
        self.session_engine = None;
        self.retry_at = None;
        self.recover_at = None;
    }

    fn suspend(&mut self) {
        if self.engine.is_none() && self.session_engine.is_none() {
            return;
        }
        self.detach_session();
        switchboard_log::log!("the PC is going to sleep; stopping Instant Replay");
        let engine = self.engine.take();
        if let (Some(a), Some(engine)) = (&mut self.auto, &engine) {
            for req in a.capture_stopping() {
                let (engine, tx, dir) = (engine.clone(), self.tx.clone(), self.settings.clips_dir());
                std::thread::spawn(move || {
                    let result = guarded(|| save_window(&engine, &req, &dir));
                    let _ = tx.send(Msg::AutoSaved(Box::new(req), result));
                });
            }
        }
        drop(engine);
        self.session_engine = None;
        self.replay = ReplayState::Starting;
        self.retry_at = Some(Instant::now() + START_IF_RESUME_MISSED);
        self.sync_tray();
        self.broadcast_state();
    }

    fn save_clip(&mut self) {
        if self.recording_now() && !self.settings.replay_enabled {
            self.mark_moment();
            return;
        }
        let Some(engine) = self.engine.clone() else {
            let message = "Instant Replay is off. Turn it on to save clips.".to_string();
            self.main.toast(false, "Nothing to save".into(), message.clone());
            self.broadcast(Event::ClipFailed { message });
            return;
        };
        if self.saving {
            return;
        }
        if let Some(s) = self.session.as_ref().filter(|s| !s.finishing) {
            s.recorder.mark("moment", "Moment", 0.0);
        }
        self.saving = true;
        self.broadcast_state();
        let seconds = self.settings.replay_seconds;
        let dir = self.settings.clips_dir();
        let name = self.settings.capture_app.as_ref().map_or_else(foreground_app_name, |a| a.name.clone());
        self.saving_game = Some(name.clone());
        let (tx, save) = (self.tx.clone(), self.saves.clone());
        std::thread::spawn(move || {
            let _save = save;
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

    fn capture_wanted(&self) -> bool {
        self.settings.replay_enabled || self.recording_now()
    }

    fn release_capture(&mut self) {
        if !self.capture_wanted() {
            self.stop_engine();
            self.start_problem = None;
            self.replay = ReplayState::Off;
        }
    }

    fn in_library(&self, file: &str) -> bool {
        !file.is_empty() && !file.contains(['/', '\\', ':']) && file.ends_with(".mp4") && self.settings.clips_dir().join(file).exists()
    }

    fn recording_now(&self) -> bool {
        self.session.as_ref().is_some_and(|s| !s.finishing)
    }

    fn toggle_session(&mut self) {
        match &mut self.session {
            Some(s) if s.finishing => s.again = !s.again,
            Some(_) => {
                let open = self.settings.record_apps.iter().map(|a| a.key.clone()).filter(|key| app_running(key));
                self.declined_apps.extend(self.auto_record.take().map(|a| a.key).into_iter().chain(open));
                self.stop_session();
            }
            None => self.start_session(true),
        }
        self.sync_tray();
        self.broadcast_state();
    }

    fn stop_session(&mut self) {
        if let Some(s) = self.session.as_mut().filter(|s| !s.finishing) {
            s.finishing = true;
            s.recorder.request_stop();
            *self.recording = false;
        }
    }

    fn foreground_changed(&mut self) {
        self.declined_apps.retain(|key| app_running(key));
        if self.session.is_some() || self.settings.record_apps.is_empty() {
            return;
        }
        let Some(app) = switchboard_capture::foreground_app() else { return };
        if !self.declined_apps.contains(&app.key) && self.settings.record_apps.iter().any(|a| a.key == app.key) {
            self.record_app(app.key);
        }
    }

    fn look_for_record_app(&mut self) {
        if self.session.is_some() {
            return;
        }
        let open = self.settings.record_apps.iter().find(|a| app_open(&a.key)).map(|a| a.key.clone());
        if let Some(key) = open {
            self.record_app(key);
        }
    }

    fn record_app(&mut self, key: String) {
        if self.session.is_none() {
            self.start_session_for(Some(&key), true);
            self.sync_tray();
            self.broadcast_state();
        }
        if self.recording_now() {
            *self.auto_record = Some(AutoRecord::new(key));
        } else {
            self.declined_apps.insert(key);
        }
    }

    fn check_record_app(&mut self) {
        let Some(auto) = self.auto_record else { return };
        if app_running(&auto.key) {
            auto.gone_since = None;
            return;
        }
        if auto.gone_since.get_or_insert_with(Instant::now).elapsed() >= RECORD_APP_GONE {
            *self.auto_record = None;
            self.stop_session();
            self.sync_tray();
        }
    }

    fn trim_sessions(&mut self, newest: &std::path::Path) {
        let Some(limit) = self.settings.session_limit_gb.map(|gb| gb as u64 * 1_000_000_000) else { return };
        let dir = self.settings.clips_dir();
        let used = match switchboard_project::store::clips_in_use(&data_dir().join("projects")) {
            Ok(used) => used,
            Err(e) => {
                switchboard_log::log!("storage limit: skipped, because the projects couldn't be read: {e:#}");
                return;
            }
        };
        let mut sessions: Vec<(std::time::SystemTime, u64, String, bool)> = self
            .index
            .clips
            .iter()
            .filter(|(file, m)| m.session && self.in_library(file))
            .filter_map(|(file, m)| {
                let info = std::fs::metadata(dir.join(file)).ok()?;
                let keep = m.favorite || used.contains(file) || same_file(&dir.join(file), newest);
                Some((info.modified().ok()?, info.len(), file.clone(), keep))
            })
            .collect();
        sessions.sort();
        let mut total: u64 = sessions.iter().map(|s| s.1).sum();
        let (mut gone, mut freed) = (0, 0);
        for (_, bytes, file, _) in sessions.iter().filter(|s| !s.3) {
            if total <= limit {
                break;
            }
            match std::fs::remove_file(dir.join(file)) {
                Ok(()) => {
                    switchboard_log::log!("storage limit: deleted a {bytes} byte session");
                    self.index.clips.remove(file);
                    total -= bytes;
                    freed += bytes;
                    gone += 1;
                }
                Err(e) => switchboard_log::log!("storage limit: couldn't delete a session: {e}"),
            }
        }
        if gone > 0 {
            let _ = self.index.save();
            let title = if gone == 1 { "Deleted the oldest session".to_string() } else { format!("Deleted the {gone} oldest sessions") };
            let size = crate::ui::library::bytes_label(freed);
            self.main.toast(true, title, format!("{size} freed to stay under your session limit"));
            self.broadcast(Event::LibraryChanged);
        }
    }

    fn start_session(&mut self, announce: bool) {
        self.start_session_for(None, announce);
    }

    fn start_session_for(&mut self, app: Option<&str>, announce: bool) {
        let dir = self.settings.clips_dir();
        let chosen = app.and_then(|key| self.settings.record_apps.iter().find(|a| a.key == key));
        let game = self.settings.capture_app.as_ref().or(chosen).map_or_else(foreground_app_name, |a| a.name.clone());
        let (ends, tx) = (self.session_ends.clone(), self.tx.clone());
        let recorder = SessionRecorder::start(&dir, &game, move |end| {
            ends.lock().unwrap_or_else(PoisonError::into_inner).push(end);
            let _ = tx.send(Msg::SessionChanged);
        });
        match recorder {
            Ok(recorder) => {
                self.session = Some(Session { recorder, finishing: false, games: HashMap::new(), again: false });
                *self.recording = true;
                let mut folders = session_folders();
                if folders.insert(dir) {
                    save_session_folders(folders);
                }
                if self.engine.is_some() {
                    self.start_session_engine();
                    self.attach_session();
                } else {
                    self.start_engine();
                }
                if announce && self.settings.show_toast {
                    self.main.toast(true, "Recording started".into(), format!("{} stops it", self.settings.record_hotkey));
                }
            }
            Err(e) => {
                *self.recording = false;
                let message = format!("{e:#}");
                switchboard_log::log!("session couldn't start: {message}");
                self.main.toast(false, "Couldn't start recording".into(), message.clone());
                self.broadcast(Event::ClipFailed { message: format!("Couldn't start recording: {message}") });
            }
        }
    }

    fn attach_session(&self) {
        if let (Some(s), Some(engine)) = (self.session.as_ref().filter(|s| !s.finishing), self.session_engine.as_ref().or(self.engine.as_ref())) {
            s.recorder.attach(engine.tap());
        }
    }

    fn detach_session(&self) {
        if let Some(s) = &self.session {
            s.recorder.detach();
        }
    }

    fn finish_session(&mut self) {
        if let Some(s) = self.session.take() {
            let Session { recorder, games, .. } = s;
            drop(recorder);
            self.session_engine = None;
            *self.recording = false;
            self.finished_games = games;
            self.take_session_ends();
            self.finished_games.clear();
        }
    }

    fn take_session_ends(&mut self) {
        let ends = std::mem::take(&mut *self.session_ends.lock().unwrap_or_else(PoisonError::into_inner));
        for end in ends {
            match end {
                SessionEnd::Part(done) => {
                    let games = self.session.as_ref().map_or(&self.finished_games, |s| &s.games);
                    let played = games.iter().max_by_key(|g| g.1).map(|g| g.0.clone());
                    self.register_session(&done, played);
                    self.trim_sessions(&done.clip.path);
                    self.glow();
                    if self.settings.show_toast {
                        let moments = match done.moments.len() {
                            0 => String::new(),
                            1 => " \u{b7} 1 moment".into(),
                            n => format!(" \u{b7} {n} moments"),
                        };
                        let title = format!("Session saved \u{b7} {}{moments}", seconds_label(done.clip.seconds));
                        self.main.toast(true, title, file_name(&done.clip.path));
                    }
                    self.broadcast(Event::ClipSaved { clip: done.clip });
                }
                SessionEnd::Ended { problem } => {
                    let session = self.session.take();
                    let (ended, again) = (session.is_some(), session.is_some_and(|s| s.again));
                    self.session_engine = None;
                    let auto = self.auto_record.take();
                    self.declined_apps.extend(auto.filter(|_| problem.is_some()).map(|a| a.key));
                    *self.recording = false;
                    if let Some(message) = problem {
                        self.main.toast(false, "Recording stopped".into(), message.clone());
                        self.broadcast(Event::ClipFailed { message: format!("Recording stopped: {message}") });
                    }
                    if again {
                        self.start_session(true);
                    } else {
                        if ended {
                            self.foreground_changed();
                        }
                        self.release_capture();
                    }
                }
            }
        }
        self.sync_tray();
        self.broadcast_state();
    }

    fn register_session(&mut self, done: &FinishedSession, played: Option<String>) {
        let game = played.unwrap_or_else(|| done.game.clone());
        let entry = self.index.entry(&file_name(&done.clip.path));
        entry.session = true;
        entry.game = Some(game);
        entry.events = done
            .moments
            .iter()
            .map(|m| EventMarker { kind: m.kind.clone(), label: m.label.clone(), offset_ms: m.offset_ms })
            .collect();
        entry.events.sort_by_key(|e| e.offset_ms);
        let _ = self.index.save();
        self.broadcast(Event::LibraryChanged);
    }

    fn recover_sessions(&self) {
        let (dir, tx) = (self.settings.clips_dir(), self.tx.clone());
        let _ = std::thread::Builder::new().name("sb-session-recover".into()).spawn(move || {
            let mut folders = session_folders();
            folders.insert(dir);
            let (mut finished, mut unfinished) = (Vec::new(), Vec::new());
            let mut unreadable = None;
            for folder in folders {
                session::sweep_unfinished_clips(&folder);
                let recovered = session::recover(&folder);
                finished.extend(recovered.finished);
                if recovered.unreadable > 0 {
                    unreadable = Some(folder.clone());
                }
                if recovered.failed > 0 {
                    unfinished.push(folder);
                }
            }
            let _ = tx.send(Msg::SessionsRecovered { finished, unfinished, unreadable });
        });
    }

    fn mark_moment(&mut self) {
        let Some(s) = self.session.as_ref().filter(|s| !s.finishing) else { return };
        s.recorder.mark("moment", "Moment", 0.0);
        if self.settings.show_toast {
            self.main.toast(true, "Moment marked".into(), format!("{} into the session", seconds_label(s.recorder.status().seconds as f32)));
        }
        self.broadcast_state();
    }

    fn session_hourly(&self) -> Option<u64> {
        let display = self.displays.get(self.settings.display_index)?;
        Some(switchboard_capture::bytes_per_hour(&self.settings.session_config(), (display.width, display.height)))
    }

    fn session_state(&self) -> Option<SessionState> {
        let s = self.session.as_ref()?;
        let st = s.recorder.status();
        let waiting = match (&self.replay, self.session_engine.as_ref().or(self.engine.as_ref())) {
            (_, Some(engine)) => engine.status().app.filter(|a| !a.recording).map(|a| format!("Waiting for {}", a.name)),
            (ReplayState::Failed { message, .. }, None) => Some(message.clone()),
            (_, None) => Some("Waiting for capture to start".into()),
        };
        Some(SessionState {
            seconds: st.seconds,
            bytes: st.bytes,
            moments: st.moments,
            free_bytes: st.free_bytes,
            finishing: s.finishing,
            waiting: waiting.filter(|_| !s.finishing),
        })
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
        let session_changed = self.recording_now() && new.session_video != self.settings.session_video;
        let restart = new.engine_key() != self.settings.engine_key() || session_changed;
        let replay_switched = new.replay_enabled != self.settings.replay_enabled;
        let apps_changed = new.record_apps != self.settings.record_apps;
        let hotkey_changed = new.hotkey != self.settings.hotkey || new.record_hotkey != self.settings.record_hotkey;
        let moved = new.clips_dir() != self.settings.clips_dir();
        let moved_session = (moved && self.recording_now()).then(|| self.auto_record.take().map(|a| a.key));
        if moved_session.is_some() {
            self.finish_session();
        }
        let autostart_changed = new.start_with_windows != self.settings.start_with_windows;
        let glow_turned_on = new.save_glow && !self.settings.save_glow;
        let guide_changed =
            new.vertical_guide != self.settings.vertical_guide || new.display_index != self.settings.display_index;
        self.settings = new;
        if guide_changed {
            self.sync_guide();
        }
        if glow_turned_on {
            self.glow();
        }
        let _ = self.settings.save();
        self.updater.set_automatic(self.settings.auto_update);
        self.sync_auto();
        if autostart_changed
            && let Err(e) = set_autostart(self.settings.start_with_windows) {
                switchboard_log::log!("autostart: {e:#}");
            }
        if hotkey_changed {
            self.main.set_shortcuts(Shortcuts::of(&self.settings));
        }
        if let Some(app) = moved_session {
            self.start_session_for(app.as_deref(), false);
            if self.recording_now() {
                *self.auto_record = app.map(AutoRecord::new);
            }
        }
        if self.capture_wanted() && switchboard_capture::encoder_abandoned() && !self.saving && self.restart_service(false) {
            return false;
        }
        if replay_switched && !restart {
            self.replay_switched();
        }
        if self.capture_wanted() && restart {
            self.start_engine();
        } else if self.capture_wanted() && self.engine.is_none() {
            self.start_main_engine();
        } else {
            self.release_capture();
        }
        if apps_changed {
            self.main.watch_foreground(!self.settings.record_apps.is_empty());
            if self.auto_record.as_ref().is_some_and(|a| !self.settings.record_apps.iter().any(|r| r.key == a.key)) {
                *self.auto_record = None;
            }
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
        let voice = self.voice.as_ref().map(Listener::status).unwrap_or_default();
        ServiceState {
            settings: self.settings.clone(),
            replay: if self.settings.replay_enabled { self.replay.clone() } else { ReplayState::Off },
            info: self.engine.as_ref().map(|e| e.live_info()),
            status: self.engine.as_ref().map(|e| e.status()),
            displays: self.displays.clone(),
            audio_devices: self.audio_devices.clone(),
            codecs: self.codecs.as_ref().map(|c| c.1.clone()).unwrap_or_default(),
            auto: self.auto.as_ref().map(Auto::status),
            hotkey_error: self.hotkey_error.clone(),
            record_hotkey_error: self.record_hotkey_error.clone(),
            session: self.session_state(),
            session_hourly: self.session_hourly(),
            voice_downloading: match voice {
                Status::Downloading(percent) => Some(percent),
                _ => None,
            },
            voice_problem: match voice {
                Status::Problem(why) => Some(why),
                _ => None,
            },
            guide_error: self.guide_error.clone(),
            saving: self.saving,
            service_memory: process_memory().0,
            build: crate::protocol::BUILD.to_string(),
            update: self.updater.status.clone(),
            ffmpeg: crate::ffmpeg_setup::state(),
        }
    }

    fn sync_voice(&mut self) {
        let recording = self.engine.is_some() || self.session_engine.is_some();
        let (phrase, device) = (&self.settings.voice_phrase, &self.settings.mic_device);
        if !self.settings.voice_save || !recording {
            self.voice = None;
        } else if self.voice.as_ref().is_none_or(|v| v.phrase != *phrase || v.device != *device) {
            let (heard, changed) = (self.tx.clone(), self.tx.clone());
            let started = Listener::start(phrase.clone(), device.clone(), move || drop(heard.send(Msg::VoiceHeard)), move || drop(changed.send(Msg::VoiceChanged)));
            match started {
                Ok(listener) => self.voice = Some(listener),
                Err(e) => {
                    switchboard_log::log!("voice: couldn't start listening: {e:#}");
                    self.settings.voice_save = false;
                }
            }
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
                    if let Some(s) = self.session.as_ref().filter(|s| !s.finishing) {
                        let now = crate::update::now_unix_ms() as f64;
                        for m in &markers {
                            let at = clip.started_unix_ms as f64 + m.offset_ms as f64;
                            let label = m.label.clone().unwrap_or_else(|| m.event_type.label().to_string());
                            s.recorder.mark(m.event_type.as_str(), &label, (now - at) / 1000.0);
                        }
                    }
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
                    self.glow();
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

    fn glow(&self) {
        if self.settings.save_glow {
            self.main.glow(self.displays.get(self.settings.display_index).map(|d| d.device_name.clone()));
        }
    }

    fn push_guide(&self) {
        let index = self.settings.vertical_guide.display_index.unwrap_or(self.settings.display_index);
        let device = self.displays.get(index).map(|d| d.device_name.clone());
        self.main.set_guide(self.settings.vertical_guide.clone(), device);
    }

    fn sync_tray(&self) {
        let replay_on = self.settings.replay_enabled && matches!(self.replay, ReplayState::Running | ReplayState::Starting);
        let recording = self.recording_now();
        let tooltip = match &self.replay {
            _ if recording && (self.engine.is_some() || self.session_engine.is_some()) => format!("Switchboard \u{b7} recording a session ({} stops it)", self.settings.record_hotkey),
            _ if recording => "Switchboard \u{b7} recording paused until capture restarts".into(),
            _ if !self.settings.replay_enabled => "Switchboard \u{b7} Instant Replay off".into(),
            ReplayState::Running => match self.engine.as_ref().and_then(|e| e.status().app).filter(|a| !a.recording) {
                Some(app) => format!("Switchboard \u{b7} waiting for {}", app.name),
                None => format!("Switchboard \u{b7} Instant Replay on ({})", self.settings.hotkey),
            },
            ReplayState::Starting => "Switchboard \u{b7} starting Instant Replay".into(),
            ReplayState::Off => "Switchboard \u{b7} Instant Replay off".into(),
            ReplayState::Failed { restarting: true, .. } => "Switchboard \u{b7} restarting Instant Replay".into(),
            ReplayState::Failed { .. } => "Switchboard \u{b7} Instant Replay failed".into(),
        };
        self.main.update_tray(TrayState { replay_on, recording, tooltip, shortcuts: Shortcuts::of(&self.settings) });
    }
}

fn engine_trouble(e: &Arc<Engine>) -> Option<String> {
    let stalled = || (e.video_lag() > VIDEO_LAG_LIMIT).then(|| "the video encoder stopped responding".to_string());
    e.status().video_error.or_else(stalled)
}

fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

fn is_driver_missing(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("0x887a0004") || lower.contains("0x887a0022")
}

fn is_device_lost(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    is_driver_missing(err)
        || lower.contains("0x887a0005")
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
    crate::ui::library::duration_label(s as f64)
}

fn condense(
    dir: &std::path::Path,
    file: &str,
    game: &str,
    parts: Vec<SessionPart>,
) -> (Vec<(CondensedPart, Option<String>)>, Option<String>) {
    let source = dir.join(file);
    let _held = crate::ui::library::hold(&source);
    let mut done = Vec::new();
    for p in parts {
        let cut = std::panic::catch_unwind(|| session::cut(&source, p.from_ms, p.to_ms, dir, game).map_err(|e| format!("{e:#}")))
            .unwrap_or_else(|_| Err("an internal error stopped the save".into()));
        match cut {
            Ok(c) => {
                let part = CondensedPart { from_ms: p.from_ms, file: file_name(&c.clip.path), lead_ms: c.lead_ms, seconds: c.clip.seconds };
                done.push((part, p.title));
            }
            Err(e) => return (done, Some(e)),
        }
    }
    (done, None)
}

fn session_folders() -> BTreeSet<PathBuf> {
    std::fs::read(session_folders_path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_session_folders(folders: BTreeSet<PathBuf>) {
    let result = serde_json::to_vec(&folders).map_err(std::io::Error::other).and_then(|b| switchboard_project::files::write(&session_folders_path(), &b));
    if let Err(e) = result {
        switchboard_log::log!("couldn't remember the session folders: {e}");
    }
}

fn session_folders_path() -> PathBuf {
    crate::settings::data_dir().join("session-folders.json")
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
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
