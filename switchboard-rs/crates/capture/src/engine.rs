//! Replay engine lifecycle: start capture, encoders and rings; save clips;
//! stop deterministically (threads joined, session cache deleted).

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::audio::{self, AudioSetup, AudioStats, Kick, Source, TrackKind};
use crate::clock::{HNS_PER_SECOND, now_hns};
use crate::cursor::{self, CursorRing, CursorTrack};
use crate::gpu::{DisplayInfo, Gpu, hardware_adapters, list_displays};
use crate::mp4;
use crate::ring::{Packet, TrackRing};
use crate::signal::Stop;
use crate::apps::{AppChoice, AppFollow, AppStatus};
use crate::video::{self, VideoCodec, VideoParams, VideoSetup, VideoStats};
use crate::wgc::{Capture, CaptureShared};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    Standard,
    High,
    Ultra,
}

impl Quality {
    fn bits_per_pixel(self) -> f64 {
        match self {
            Quality::Standard => 0.10,
            Quality::High => 0.14,
            Quality::Ultra => 0.20,
        }
    }
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub display_index: usize,
    pub app: Option<AppChoice>,
    pub fps: u32,
    pub target_height: u32,
    pub quality: Quality,
    pub codec: VideoCodec,
    pub replay_seconds: u32,
    pub game_audio: bool,
    pub chat_audio: bool,
    pub microphone: bool,
    /// Output device for Game; None captures every app (except Discord when Chat is on).
    pub game_device: Option<String>,
    /// Output device for Chat; None captures the Discord app.
    pub chat_device: Option<String>,
    /// Input device for Microphone; None follows the Windows default.
    pub mic_device: Option<String>,
    pub cursor: bool,
    /// Write `<clip>.cursor.json` (pointer path and clicks) beside each clip.
    /// Independent of `cursor`, which draws the pointer into the video.
    pub cursor_track: bool,
    pub cache_dir: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineInfo {
    pub display: String,
    #[serde(default)]
    pub display_id: String,
    pub adapter: String,
    pub encoder: String,
    #[serde(default)]
    pub codec: VideoCodec,
    #[serde(default)]
    pub codec_note: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// Chat app whose audio is split into the Chat track, if one was found.
    pub chat_app: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackStatus {
    pub kind: TrackKind,
    pub level: f32,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineStatus {
    pub buffered_seconds: f32,
    pub frames_captured: u64,
    pub frames_encoded: u64,
    pub frames_skipped: u64,
    /// Frames dropped because the encoder still held every NV12 target or
    /// had not asked for input in time.
    #[serde(default)]
    pub frames_dropped: u64,
    #[serde(default)]
    pub capture_reopens: u64,
    #[serde(default)]
    pub capture_blind: bool,
    pub cache_bytes: u64,
    pub tracks: Vec<TrackStatus>,
    pub video_error: Option<String>,
    #[serde(default)]
    pub app: Option<AppStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedClip {
    pub path: PathBuf,
    pub seconds: f32,
    pub bytes: u64,
    /// Wall-clock start of the saved video (after keyframe alignment), Unix ms.
    #[serde(default)]
    pub started_unix_ms: u64,
    /// The `.cursor.json` written beside the clip, when the track is on.
    #[serde(default)]
    pub cursor_track: Option<PathBuf>,
    /// Why the cursor track was not written; the clip itself was saved.
    #[serde(default)]
    pub cursor_error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Follow {
    EverythingButChat,
    Chat,
    App,
}

struct AudioTrack {
    kind: TrackKind,
    follow: Option<Follow>,
    source: Arc<Mutex<Source>>,
    retarget: Arc<AtomicBool>,
    ring: Arc<TrackRing>,
    stats: Arc<AudioStats>,
    kick: Arc<Kick>,
    error: Arc<Mutex<Option<String>>>,
}

/// How long a save waits for audio tracks to flush what they have captured.
const KICK_WAIT: Duration = Duration::from_millis(100);
/// How long stopping waits for workers before leaving them to finish alone.
const JOIN_TIMEOUT: Duration = Duration::from_secs(10);
/// A save refuses a ring whose newest video is older than this: the video
/// path stopped, and saving would repeat old footage as if it were new.
const STALE_VIDEO_HNS: i64 = 3 * HNS_PER_SECOND;

/// The session's cache directory, deleted when the engine and every worker
/// thread have released it. A worker that outlives a stop therefore never
/// has files deleted under it.
pub(crate) struct SessionDir(PathBuf);

impl Drop for SessionDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Signals `done` when a worker exits, including by panic.
struct DoneGuard(mpsc::Sender<()>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Everything started so far. Dropping it stops capture, then wakes and
/// joins every worker, so a start that fails halfway cleans up what it began.
struct Workers {
    stop: Arc<Stop>,
    capture: Arc<Mutex<Option<Capture>>>,
    threads: Vec<(String, JoinHandle<()>)>,
    done_tx: mpsc::Sender<()>,
    /// In a Mutex only so `Engine` is Sync; just `shutdown` touches it.
    done: Mutex<mpsc::Receiver<()>>,
    session: Arc<SessionDir>,
    join_timeout: Duration,
}

impl Workers {
    fn new(stop: Arc<Stop>, session: Arc<SessionDir>, join_timeout: Duration) -> Workers {
        let (done_tx, done) = mpsc::channel();
        Workers {
            stop,
            capture: Arc::new(Mutex::new(None)),
            threads: Vec::new(),
            done_tx,
            done: Mutex::new(done),
            session,
            join_timeout,
        }
    }

    fn spawn(&mut self, name: String, f: impl FnOnce() + Send + 'static) -> Result<()> {
        let done = DoneGuard(self.done_tx.clone());
        let session = self.session.clone();
        let handle = std::thread::Builder::new().name(name.clone()).spawn(move || {
            let _done = done;
            let _session = session;
            f();
        })?;
        self.threads.push((name, handle));
        Ok(())
    }

    /// Idempotent.
    fn shutdown(&mut self) {
        self.stop.set();
        // Stop new frames first.
        self.capture.lock().unwrap().take();
        let deadline = Instant::now() + self.join_timeout;
        let mut exited = 0;
        let done = self.done.lock().unwrap();
        while exited < self.threads.len() {
            match done.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(()) => exited += 1,
                Err(_) => break,
            }
        }
        drop(done);
        let all = exited >= self.threads.len();
        for (name, handle) in self.threads.drain(..) {
            if all || handle.is_finished() {
                let _ = handle.join();
            } else {
                // Every wait in the workers ends on the stop event, so this
                // means a driver call is stuck. Leave the thread; its session
                // files go when it exits.
                switchboard_log::log!("engine worker {name} did not stop within {:?}", self.join_timeout);
            }
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct Engine {
    pub info: EngineInfo,
    workers: Workers,
    capture: Arc<CaptureShared>,
    video_ring: Arc<TrackRing>,
    video_params: Arc<Mutex<VideoParams>>,
    video_stats: Arc<VideoStats>,
    audio: Vec<AudioTrack>,
    cursor_track: Option<Arc<CursorTrack>>,
    chat: Mutex<Option<(u32, String)>>,
    app: Option<Arc<AppFollow>>,
    app_pid: AtomicU64,
    replay_hns: i64,
    save_lock: Mutex<()>,
    kick_seq: AtomicU64,
    started_hns: i64,
}

impl Engine {
    pub fn start(cfg: &EngineConfig) -> Result<Engine> {
        crate::mf::init_thread();
        let displays = list_displays()?;
        let display = displays
            .get(cfg.display_index)
            .or_else(|| displays.first())
            .ok_or_else(|| anyhow!("no display attached"))?
            .clone();
        let mut order = vec![display.adapter_index];
        for adapter in hardware_adapters() {
            if !order.contains(&adapter) {
                order.push(adapter);
            }
        }
        let mut first_error = None;
        for adapter in order {
            let gpu = match Gpu::for_adapter(adapter) {
                Ok(g) => g,
                Err(e) => {
                    first_error.get_or_insert(e);
                    continue;
                }
            };
            if gpu.vendor_id == crate::amf::AMD_VENDOR_ID && crate::amf::abandoned() {
                first_error.get_or_insert_with(|| {
                    anyhow!(
                        "hardware encoder: AMD's video encoder stopped working {} times; restart Switchboard to record again",
                        crate::amf::ABANDON_LIMIT
                    )
                });
                continue;
            }
            let mut codec = cfg.codec;
            let mut note = None;
            if video::known_broken(&gpu, codec) {
                note = Some(format!("{} stopped working on this graphics card, so Switchboard is recording H.264", codec.label()));
                codec = VideoCodec::H264;
            }
            match Self::start_on(cfg, &display, gpu.clone(), codec) {
                Ok(engine) => return Ok(engine.noted(note)),
                Err(e) if codec != VideoCodec::H264 => {
                    switchboard_log::log!("engine: {} failed on {} ({e:#}); trying H.264", codec.label(), gpu.adapter_name);
                    let note = format!("{} could not start on this graphics card, so Switchboard is recording H.264", codec.label());
                    match Self::start_on(cfg, &display, gpu, VideoCodec::H264) {
                        Ok(engine) => return Ok(engine.noted(Some(note))),
                        Err(e) => {
                            first_error.get_or_insert(e);
                        }
                    }
                }
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }
        Err(first_error.unwrap_or_else(|| anyhow!("no graphics adapter can record this display")))
    }

    fn noted(mut self, note: Option<String>) -> Engine {
        self.info.codec_note = note;
        self
    }

    fn start_on(cfg: &EngineConfig, display: &DisplayInfo, gpu: Gpu, codec: VideoCodec) -> Result<Engine> {
        let display = display.clone();
        let (width, height) = video::output_size(display.width, display.height, cfg.target_height);
        let bitrate = video_bitrate(cfg, (width, height), codec);

        let t0 = now_hns();
        std::fs::create_dir_all(&cfg.cache_dir)?;
        clean_stale_sessions(&cfg.cache_dir);
        let session_dir = cfg.cache_dir.join(format!("session-{}-{}", std::process::id(), t0));
        std::fs::create_dir_all(&session_dir)?;
        let session = Arc::new(SessionDir(session_dir.clone()));
        let stop = Arc::new(Stop::new()?);
        let mut workers = Workers::new(stop.clone(), session, JOIN_TIMEOUT);

        let app = cfg.app.as_ref().map(|a| Arc::new(AppFollow::new(&a.key, &a.name)));
        let capture_shared = if app.is_some() {
            let shared = Arc::new(CaptureShared::default());
            shared.last_frame_hns.store(now_hns(), Ordering::Relaxed);
            shared
        } else {
            let capture = Capture::start_display(&gpu, &display, cfg.cursor).context("display capture")?;
            let shared = capture.shared.clone();
            *workers.capture.lock().unwrap() = Some(capture);
            shared
        };

        // Keep a little more than requested so a save never comes up short.
        let retain_s = cfg.replay_seconds as u64 + 3;
        let retain = retain_s as i64 * HNS_PER_SECOND;
        // Byte ceiling per ring: twice the retained window plus 20 s at the
        // peak rate. Only a save stalled for tens of seconds reaches it.
        let ceiling = |bytes_per_second: u64| (retain_s * 2 + 20) * bytes_per_second;

        let video_ring = TrackRing::new(&session_dir, "video", retain, ceiling(bitrate as u64 / 2 * 3 / 8));
        let video_params = Arc::new(Mutex::new(VideoParams::default()));
        let video_stats = Arc::new(VideoStats::default());
        let (ready_tx, ready_rx) = mpsc::channel();
        let setup = VideoSetup {
            gpu: gpu.clone(),
            capture: capture_shared.clone(),
            source: workers.capture.clone(),
            ring: video_ring.clone(),
            params: video_params.clone(),
            stats: video_stats.clone(),
            stop: stop.clone(),
            app: app.clone(),
            cursor: cfg.cursor,
            codec,
            width,
            height,
            fps: cfg.fps,
            bitrate,
            t0,
        };
        let stats = video_stats.clone();
        workers.spawn("sb-video".into(), move || {
            if catch_unwind(AssertUnwindSafe(|| video::run(setup, ready_tx))).is_err() {
                *stats.error.lock().unwrap_or_else(|e| e.into_inner()) = Some("the video pipeline ran into an internal error".into());
            }
        })?;
        let encoder = match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(name)) => name,
            Ok(Err(e)) => return Err(e.context("hardware encoder")),
            Err(_) => bail!("hardware encoder did not start"),
        };

        // Same window as the video ring, plus slack for encoder latency.
        let cursor_track = if cfg.cursor_track {
            let geometry = match &app {
                Some(_) => cursor::output_geometry(display.index, width, height),
                None => cursor::display_geometry(&display, width, height),
            };
            let track = Arc::new(CursorTrack {
                geometry,
                ring: Mutex::new(CursorRing::new(retain + 2 * HNS_PER_SECOND)),
                app: app.clone(),
            });
            let (t, s) = (track.clone(), stop.clone());
            workers.spawn("sb-cursor".into(), move || cursor::run(t, s))?;
            Some(track)
        } else {
            None
        };

        // Discord is split out of Game only when Chat follows the Discord app.
        let follows_chat = cfg.chat_audio && cfg.chat_device.is_none();
        let chat = if follows_chat { find_chat_app() } else { None };
        let mut wanted = Vec::new();
        if cfg.game_audio {
            match &cfg.game_device {
                Some(id) => wanted.push((TrackKind::Game, Source::OutputDevice(id.clone()), None)),
                None if app.is_some() => wanted.push((TrackKind::Game, Source::Idle, Some(Follow::App))),
                None if follows_chat => wanted.push((TrackKind::Game, game_source(&chat), Some(Follow::EverythingButChat))),
                None => wanted.push((TrackKind::Game, Source::LoopbackExcluding(audio::own_pid()), None)),
            }
        }
        if cfg.chat_audio {
            match &cfg.chat_device {
                Some(id) => wanted.push((TrackKind::Chat, Source::OutputDevice(id.clone()), None)),
                None => wanted.push((TrackKind::Chat, chat_source(&chat), Some(Follow::Chat))),
            }
        }
        if cfg.microphone {
            let source = match &cfg.mic_device {
                Some(id) => Source::InputDevice(id.clone()),
                None => Source::DefaultMicrophone,
            };
            wanted.push((TrackKind::Microphone, source, None));
        }
        let mut audio_tracks = Vec::new();
        for (kind, source, follow) in wanted {
            let source = Arc::new(Mutex::new(source));
            let retarget = Arc::new(AtomicBool::new(false));
            let ring = TrackRing::new(&session_dir, kind.label(), retain, ceiling(audio::AAC_BYTES_PER_SECOND as u64 * 2));
            let stats = Arc::new(AudioStats::default());
            let kick = Arc::new(Kick::new()?);
            let error = Arc::new(Mutex::new(None));
            let setup = AudioSetup {
                kind,
                source: source.clone(),
                retarget: retarget.clone(),
                ring: ring.clone(),
                stats: stats.clone(),
                stop: stop.clone(),
                kick: kick.clone(),
                t0,
                max_fill_hns: retain,
                error: error.clone(),
            };
            let failed = error.clone();
            workers.spawn(format!("sb-audio-{}", kind.label()), move || {
                if catch_unwind(AssertUnwindSafe(|| audio::run(setup))).is_err() {
                    *failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{}: stopped after an internal error", kind.label()));
                }
            })?;
            audio_tracks.push(AudioTrack { kind, follow, source, retarget, ring, stats, kick, error });
        }

        Ok(Engine {
            info: EngineInfo {
                display: display.label(),
                display_id: display.id.clone(),
                adapter: gpu.adapter_name.clone(),
                encoder,
                codec,
                codec_note: None,
                width,
                height,
                fps: cfg.fps,
                bitrate,
                chat_app: chat.as_ref().map(|c| c.1.clone()),
            },
            workers,
            capture: capture_shared,
            video_ring,
            video_params,
            video_stats,
            audio: audio_tracks,
            cursor_track,
            chat: Mutex::new(chat),
            app,
            app_pid: AtomicU64::new(0),
            replay_hns: cfg.replay_seconds as i64 * HNS_PER_SECOND,
            save_lock: Mutex::new(()),
            kick_seq: AtomicU64::new(0),
            started_hns: t0,
        })
    }

    /// Microphone levels captured since the last call (10 ms frames, dBFS).
    ///
    /// Levels cost work on every microphone packet, so they are computed
    /// only while someone consumes them: calling this opts in, and they stop
    /// again once no call has happened for 2 s. `set_mic_levels` controls
    /// the same switch explicitly.
    pub fn drain_mic_levels(&self) -> Vec<f32> {
        let Some(a) = self.mic() else { return Vec::new() };
        a.stats.levels_drained_at.store(now_hns(), Ordering::Relaxed);
        a.stats.levels_wanted.store(true, Ordering::Relaxed);
        a.stats.frames_dbfs.lock().unwrap().drain(..).collect()
    }

    /// Turns microphone level frames on or off (off by default).
    pub fn set_mic_levels(&self, enabled: bool) {
        let Some(a) = self.mic() else { return };
        a.stats.levels_drained_at.store(now_hns(), Ordering::Relaxed);
        a.stats.levels_wanted.store(enabled, Ordering::Relaxed);
        if !enabled {
            a.stats.frames_dbfs.lock().unwrap().clear();
        }
    }

    fn mic(&self) -> Option<&AudioTrack> {
        self.audio.iter().find(|a| a.kind == TrackKind::Microphone)
    }

    pub fn follows_chat_app(&self) -> bool {
        self.audio.iter().any(|a| a.follow == Some(Follow::Chat))
    }

    pub fn follow_chat_app(&self) -> bool {
        if !self.follows_chat_app() {
            return false;
        }
        let found = find_chat_app();
        let mut current = self.chat.lock().unwrap();
        if found.as_ref().map(|c| c.0) == current.as_ref().map(|c| c.0) {
            return false;
        }
        switchboard_log::log!("chat app: {} -> {}", label_of(&current), label_of(&found));
        for a in &self.audio {
            let next = match a.follow {
                Some(Follow::EverythingButChat) => game_source(&found),
                Some(Follow::Chat) => chat_source(&found),
                Some(Follow::App) | None => continue,
            };
            *a.source.lock().unwrap() = next;
            a.retarget.store(true, Ordering::Relaxed);
        }
        *current = found;
        true
    }

    pub fn follows_app(&self) -> bool {
        self.app.is_some()
    }

    fn app_start(&self, from: i64) -> Result<i64> {
        let Some(app) = &self.app else { return Ok(from) };
        let status = app.status();
        let open = app.recording_since();
        let Some(since) = open.or_else(|| self.closed_session(app)) else {
            bail!("Switchboard is waiting for {} to open, so there is nothing to save yet", status.name);
        };
        match self.video_ring.first_key_from(since) {
            Some(first) => Ok(from.max(first)),
            None if open.is_some() => bail!("{} only just opened; try again in a second", status.name),
            None => bail!("nothing from {} is left in the replay buffer", status.name),
        }
    }

    fn closed_session(&self, app: &AppFollow) -> Option<i64> {
        let since = app.last_session()?;
        let newest = self.video_ring.newest_pts()?;
        (newest >= since && now_hns() - newest <= self.replay_hns).then_some(since)
    }

    pub fn follow_app(&self) -> bool {
        let Some(app) = &self.app else { return false };
        let pid = app.pid.load(Ordering::Relaxed) as u64;
        if self.app_pid.swap(pid, Ordering::Relaxed) == pid {
            return false;
        }
        let source = if pid == 0 { Source::Idle } else { Source::LoopbackOnly(pid as u32) };
        for a in self.audio.iter().filter(|a| a.follow == Some(Follow::App)) {
            *a.source.lock().unwrap() = source.clone();
            a.retarget.store(true, Ordering::Relaxed);
        }
        true
    }

    pub fn tap(&self) -> SessionTap {
        SessionTap {
            video: self.video_ring.clone(),
            params: self.video_params.clone(),
            audio: self.audio.iter().map(|a| (a.kind, a.ring.clone())).collect(),
            _files: self.workers.session.clone(),
        }
    }

    pub fn live_info(&self) -> EngineInfo {
        let mut info = self.info.clone();
        if self.follows_chat_app() {
            info.chat_app = self.chat.lock().unwrap().as_ref().map(|c| c.1.clone());
        }
        if let Some(encoder) = self.video_stats.encoder.lock().unwrap().clone() {
            info.encoder = encoder;
        }
        info
    }

    pub fn status(&self) -> EngineStatus {
        let buffered = match (self.video_ring.oldest_pts(), self.video_ring.newest_pts()) {
            (Some(a), Some(b)) => (b - a) as f32 / HNS_PER_SECOND as f32,
            _ => 0.0,
        };
        EngineStatus {
            buffered_seconds: buffered,
            frames_captured: self.capture.frames.load(Ordering::Relaxed),
            frames_encoded: self.video_stats.encoded.load(Ordering::Relaxed),
            frames_skipped: self.video_stats.skipped.load(Ordering::Relaxed),
            frames_dropped: self.video_stats.dropped.load(Ordering::Relaxed),
            capture_reopens: self.video_stats.capture_reopens.load(Ordering::Relaxed),
            capture_blind: self.video_stats.capture_blind.load(Ordering::Relaxed),
            cache_bytes: self.video_ring.bytes() + self.audio.iter().map(|a| a.ring.bytes()).sum::<u64>(),
            tracks: self
                .audio
                .iter()
                .map(|a| TrackStatus {
                    kind: a.kind,
                    level: a.stats.level.load(Ordering::Relaxed) as f32 / 32767.0,
                    error: a.error.lock().unwrap().clone(),
                })
                .collect(),
            video_error: self.video_stats.error.lock().unwrap().clone(),
            app: self.app.as_ref().map(|a| {
                let mut status = a.status();
                status.recent = !status.recording && self.closed_session(a).is_some();
                status
            }),
        }
    }

    /// How far the newest encoded video trails real time (a frame or two when
    /// healthy). While nothing is encoded yet, how long the video thread has
    /// been silent: a display that sends no frames is not a stuck encoder.
    pub fn video_lag(&self) -> Duration {
        let alive = self.video_stats.alive_hns.load(Ordering::Relaxed).max(self.started_hns);
        let mut newest = self.video_ring.newest_pts().unwrap_or(alive);
        if let Some(app) = &self.app {
            let Some(since) = app.recording_since() else { return Duration::ZERO };
            match self.video_ring.newest_pts() {
                Some(n) if n >= since => newest = n,
                _ => return Duration::ZERO,
            }
        }
        Duration::from_nanos(((now_hns() - newest).max(0) as u64).saturating_mul(100))
    }

    /// Internal counters for soak measurements.
    #[doc(hidden)]
    pub fn debug_counters(&self) -> String {
        let v = &self.video_stats;
        let mut s = format!(
            "video: dropped={} encoder_waits={} capture_reopens={} ring_writes={} forced_evictions={}",
            v.dropped.load(Ordering::Relaxed),
            v.encoder_waits.load(Ordering::Relaxed),
            v.capture_reopens.load(Ordering::Relaxed),
            self.video_ring.counters.writes.load(Ordering::Relaxed),
            self.video_ring.counters.forced_evictions.load(Ordering::Relaxed),
        );
        for a in &self.audio {
            let st = &a.stats;
            s += &format!(
                "\n{}: packets={} wakeups={} ring_writes={} encoder_allocs={} silence_frames={} discontinuities={} level_frames_queued={}",
                a.kind.label(),
                st.packets.load(Ordering::Relaxed),
                st.wakeups.load(Ordering::Relaxed),
                a.ring.counters.writes.load(Ordering::Relaxed),
                st.encoder_allocations.load(Ordering::Relaxed),
                st.silence_filled.load(Ordering::Relaxed),
                st.discontinuities.load(Ordering::Relaxed),
                st.frames_dbfs.lock().unwrap().len(),
            );
        }
        s
    }

    /// Writes the last `seconds` to `dir`. Starts on the keyframe at or before
    /// the requested point, so clips run up to one second longer, never shorter.
    pub fn save(&self, seconds: u32, dir: &Path, source_name: &str) -> Result<SavedClip> {
        self.app_start(0)?;
        let end = self.video_ring.newest_pts().ok_or_else(|| anyhow!("the replay buffer is still empty"))?;
        self.save_range(end - seconds as i64 * HNS_PER_SECOND, end, dir, source_name)
    }

    /// Asks every running audio track to flush what it has captured into its
    /// ring (they normally batch ~100 ms) and waits briefly for them.
    fn flush_audio(&self) {
        let seq = self.kick_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let running: Vec<&AudioTrack> =
            self.audio.iter().filter(|a| a.stats.running.load(Ordering::Relaxed)).collect();
        for a in &running {
            a.kick.request(seq);
        }
        let deadline = Instant::now() + KICK_WAIT;
        for a in running {
            a.kick.wait(seq, deadline);
        }
    }

    /// Saves an explicit window of the capture clock (100 ns QPC units, see
    /// `clock::system_to_hns`). The end is clamped to what has been encoded;
    /// the start moves back to the previous keyframe.
    /// The newest captured frame fitted into `w` x `h`, as RGBA, scaled on
    /// the GPU. Used for clip thumbnails at save time.
    pub fn snapshot_rgba(&self, w: u32, h: u32) -> Result<Vec<u8>> {
        crate::snapshot::snapshot_rgba(&self.capture, w, h)
    }

    pub fn save_range(&self, from: i64, until: i64, dir: &Path, source_name: &str) -> Result<SavedClip> {
        let from = self.app_start(from)?;
        let _guard = self.save_lock.lock().unwrap();
        self.flush_audio();
        let newest = self.video_ring.newest_pts().ok_or_else(|| anyhow!("the replay buffer is still empty"))?;
        let lag = now_hns() - newest;
        if lag > STALE_VIDEO_HNS && self.app.as_ref().is_none_or(|a| a.recording_since().is_some()) {
            bail!(
                "Instant Replay stopped receiving video {} ago, so there is nothing new to save. It restarts automatically; try again in a few seconds",
                lag_label(lag)
            );
        }
        let end = until.min(newest);
        if end <= from {
            bail!("that moment is no longer in the replay buffer");
        }
        // Each range pins only the segments it references until the save ends.
        let mut pins = Vec::new();
        let (vpk, pin) = self.video_ring.range_from_keyframe(from, end);
        pins.push(pin);
        if vpk.is_empty() || !vpk[0].key {
            bail!("the replay buffer has no complete video yet");
        }
        let Some(video_codec) = self.video_params.lock().unwrap().mp4_codec() else {
            bail!("the encoder has not produced stream headers yet");
        };
        let v_start = vpk[0].pts;
        let v_end = vpk.last().map(|p| p.pts + p.dur).unwrap();

        let mut tracks = Vec::new();
        let samples = vpk
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let next = vpk.get(i + 1).map(|n| n.pts).unwrap_or(p.pts + p.dur);
                let d = to_90k(next - v_start) - to_90k(p.pts - v_start);
                mp4::Sample { size: p.len, duration: d.max(1) as u32, key: p.key }
            })
            .collect();
        tracks.push(mp4::Track {
            name: "Video".into(),
            codec: video_codec,
            timescale: VIDEO_TS,
            samples,
            start_offset: 0,
        });
        let mut packet_lists = vec![(None, vpk)];
        for a in &self.audio {
            let (mut pk, pin) = a.ring.range(v_start, v_end);
            pins.push(pin);
            pk.drain(..audio_run_start(&pk));
            if pk.is_empty() {
                continue;
            }
            let rate = audio::SAMPLE_RATE as i64;
            let offset = ((pk[0].pts - v_start) as i128 * rate as i128 / HNS_PER_SECOND as i128) as i64;
            tracks.push(mp4::Track {
                name: a.kind.label().into(),
                codec: aac_codec(),
                timescale: audio::SAMPLE_RATE,
                samples: pk.iter().map(|p| mp4::Sample { size: p.len, duration: 1024, key: true }).collect(),
                start_offset: offset,
            });
            packet_lists.push((Some(a), pk));
        }

        std::fs::create_dir_all(dir)?;
        let path = unique_clip_path(dir, source_name);
        let partial = path.with_extension("mp4.clip-writing");
        let mut readers: Vec<_> = packet_lists
            .iter()
            .map(|(a, _)| match a {
                None => self.video_ring.reader(),
                Some(a) => a.ring.reader(),
            })
            .collect();
        let result = mp4::write(&partial, &tracks, |t, i, buf| readers[t].read(&packet_lists[t].1[i], buf));
        drop(readers);
        drop(pins);
        if let Err(e) = result {
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
        std::fs::rename(&partial, &path)?;
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        // The clip's first frame (v_start) is t = 0 of its cursor track.
        let (cursor_track, cursor_error) = match &self.cursor_track {
            Some(track) => match track.write(&path, v_start, v_end) {
                Ok(p) => (Some(p), None),
                Err(e) => (None, Some(format!("{e:#}"))),
            },
            None => (None, None),
        };
        Ok(SavedClip {
            path,
            seconds: (v_end - v_start) as f32 / HNS_PER_SECOND as f32,
            bytes,
            started_unix_ms: crate::clock::hns_to_unix_ms(v_start),
            cursor_track,
            cursor_error,
        })
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // Workers stop and join first; the session directory goes when the
        // last reference to it (engine or a straggling worker) is released.
        self.workers.shutdown();
    }
}

pub struct SessionTap {
    pub(crate) video: Arc<TrackRing>,
    pub(crate) params: Arc<Mutex<VideoParams>>,
    pub(crate) audio: Vec<(TrackKind, Arc<TrackRing>)>,
    _files: Arc<SessionDir>,
}

pub(crate) const VIDEO_TS: u32 = 90_000;

pub(crate) fn to_90k(hns: i64) -> i64 {
    let num = hns as i128 * VIDEO_TS as i128;
    let half = HNS_PER_SECOND as i128 / 2;
    ((if num >= 0 { num + half } else { num - half }) / HNS_PER_SECOND as i128) as i64
}

pub(crate) fn aac_codec() -> mp4::Codec {
    mp4::Codec::Aac {
        sample_rate: audio::SAMPLE_RATE,
        channels: audio::CHANNELS,
        asc: audio::audio_specific_config().to_vec(),
        bitrate: audio::AAC_BYTES_PER_SECOND * 8,
    }
}

fn lag_label(hns: i64) -> String {
    let s = hns / HNS_PER_SECOND;
    match s {
        0..=119 => format!("{s} seconds"),
        120..=7199 => format!("{} minutes", s / 60),
        _ => format!("{} hours", s / 3600),
    }
}

/// Index where the last continuous run of audio packets starts. MP4 audio
/// samples play back to back, so packets before a timeline discontinuity
/// (sleep/resume, a stalled device) would shift everything after it.
fn audio_run_start(pk: &[Packet]) -> usize {
    const SLACK: i64 = 10 * 10_000; // 10 ms
    (1..pk.len()).rev().find(|&i| (pk[i].pts - (pk[i - 1].pts + pk[i - 1].dur)).abs() > SLACK).unwrap_or(0)
}

fn video_bitrate(cfg: &EngineConfig, (width, height): (u32, u32), codec: VideoCodec) -> u32 {
    let efficiency = if codec == VideoCodec::H264 { 1.0 } else { 0.7 };
    ((width as f64 * height as f64 * cfg.fps as f64 * cfg.quality.bits_per_pixel() * efficiency) as u32).clamp(4_000_000, 80_000_000)
}

pub fn bytes_per_hour(cfg: &EngineConfig, display: (i32, i32)) -> u64 {
    let size = video::output_size(display.0, display.1, cfg.target_height);
    video_bitrate(cfg, size, cfg.codec) as u64 / 8 * 3600
}

/// Removes cache directories left by earlier processes. This process's own
/// directories are removed by their `SessionDir` guards.
fn clean_stale_sessions(cache: &Path) {
    let own = format!("session-{}-", std::process::id());
    let Ok(entries) = std::fs::read_dir(cache) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with("session-") && !name.starts_with(&own) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

// ------------------------------------------------------------ naming

pub fn unique_clip_path(dir: &Path, source: &str) -> PathBuf {
    let stem = format!("SB_{}_{}", sanitize(source), local_timestamp());
    let mut candidate = dir.join(format!("{stem}.mp4"));
    let mut n = 2;
    // A leftover cursor track from a deleted clip is not overwritten either.
    let taken = |path: &Path| {
        let busy = ["clip-writing", "cut-writing", "session-writing"].iter().any(|s| path.with_extension(format!("mp4.{s}")).exists());
        busy || path.exists() || cursor::cursor_track_path(path).exists()
    };
    while taken(&candidate) {
        candidate = dir.join(format!("{stem}_{n}.mp4"));
        n += 1;
    }
    candidate
}

fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace() && !"<>:\"/\\|?*".contains(*c))
        .take(80)
        .collect();
    let s = s.trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() { "Desktop".into() } else { s }
}

fn local_timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

// ------------------------------------------------------------ processes

struct Proc {
    pid: u32,
    parent: u32,
    exe: String,
}

fn processes() -> Vec<Proc> {
    use windows::Win32::System::Diagnostics::ToolHelp::*;
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let end = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                out.push(Proc {
                    pid: e.th32ProcessID,
                    parent: e.th32ParentProcessID,
                    exe: String::from_utf16_lossy(&e.szExeFile[..end]),
                });
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = windows::Win32::Foundation::CloseHandle(snap);
    }
    out
}

fn game_source(chat: &Option<(u32, String)>) -> Source {
    Source::LoopbackExcluding(chat.as_ref().map(|c| c.0).unwrap_or_else(audio::own_pid))
}

fn chat_source(chat: &Option<(u32, String)>) -> Source {
    chat.as_ref().map(|c| Source::LoopbackOnly(c.0)).unwrap_or(Source::Idle)
}

fn label_of(chat: &Option<(u32, String)>) -> String {
    chat.as_ref().map(|c| format!("{} ({})", c.1, c.0)).unwrap_or_else(|| "none".into())
}

const CHAT_APPS: [(&str, &str); 8] = [
    ("discord.exe", "Discord"),
    ("discordptb.exe", "Discord PTB"),
    ("discordcanary.exe", "Discord Canary"),
    ("vesktop.exe", "Vesktop"),
    ("legcord.exe", "Legcord"),
    ("teamspeak.exe", "TeamSpeak"),
    ("ts3client_win64.exe", "TeamSpeak 3"),
    ("mumble.exe", "Mumble"),
];

/// Root process of a running chat app, so its whole tree can be split out.
pub fn find_chat_app() -> Option<(u32, String)> {
    let procs = processes();
    for (exe, label) in CHAT_APPS {
        let same: Vec<&Proc> = procs.iter().filter(|p| p.exe.eq_ignore_ascii_case(exe)).collect();
        if let Some(root) = same.iter().find(|p| !same.iter().any(|q| q.pid == p.parent)) {
            return Some((root.pid, label.to_string()));
        }
    }
    None
}

/// Name for the clip file: the foreground app, or "Desktop".
pub fn foreground_app_name() -> String {
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let hwnd = GetForegroundWindow();
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == std::process::id() {
            return "Desktop".into();
        }
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return "Desktop".into() };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(h);
        if !ok {
            return "Desktop".into();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let stem = Path::new(&path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let lower = stem.to_ascii_lowercase();
        // Switchboard's own window runs in another process; saving from it is
        // not a game.
        if lower == "explorer" || lower == "searchhost" || lower.starts_with("switchboard") || lower.is_empty() {
            return "Desktop".into();
        }
        let mut name = stem;
        for suffix in ["-Win64-Shipping", "-WinGDK-Shipping", "_x64", "-Win64", "_dx12", "_dx11"] {
            if let Some(s) = name.strip_suffix(suffix) {
                name = s.to_string();
            }
        }
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_names_are_safe_and_unique() {
        assert_eq!(sanitize("Valorant"), "Valorant");
        assert_eq!(sanitize("a<b>:c/d\\e|f?g*h\"i"), "abcdefghi");
        assert_eq!(sanitize("   "), "Desktop");
        assert_eq!(sanitize("name..."), "name");
        let dir = std::env::temp_dir().join(format!("sb-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = unique_clip_path(&dir, "Game");
        std::fs::write(&first, b"x").unwrap();
        let second = unique_clip_path(&dir, "Game");
        assert_ne!(first, second);
        let name = first.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("SB_Game_") && name.ends_with(".mp4"));
        // An orphaned cursor track also claims its name.
        std::fs::write(cursor::cursor_track_path(&second), b"{}").unwrap();
        let third = unique_clip_path(&dir, "Game");
        assert!(third != first && third != second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_after_a_discontinuity_is_kept_alone() {
        let frame = 213_333;
        let mut pk: Vec<Packet> = (0..10).map(|i| Packet::at(i * frame, frame)).collect();
        assert_eq!(audio_run_start(&pk), 0);
        // One hour later the track resumes.
        let resume = 3600 * HNS_PER_SECOND;
        pk.extend((0..5).map(|i| Packet::at(resume + i * frame, frame)));
        assert_eq!(audio_run_start(&pk), 10);
        assert_eq!(audio_run_start(&[]), 0);
    }

    fn session(name: &str) -> (PathBuf, Arc<SessionDir>) {
        let dir = std::env::temp_dir().join(format!("sb-workers-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("seg.bin"), b"x").unwrap();
        (dir.clone(), Arc::new(SessionDir(dir)))
    }

    #[test]
    fn dropping_workers_wakes_joins_and_cleans_up() {
        let (dir, session) = session("join");
        let stop = Arc::new(Stop::new().unwrap());
        let mut w = Workers::new(stop.clone(), session, Duration::from_secs(10));
        let exited = Arc::new(AtomicU64::new(0));
        for i in 0..3 {
            let (stop, exited) = (stop.clone(), exited.clone());
            w.spawn(format!("t{i}"), move || {
                // A worker blocked in a long cancellable wait.
                stop.sleep(60_000);
                exited.fetch_add(1, Ordering::Relaxed);
            })
            .unwrap();
        }
        // A start that fails here drops `w` just like this.
        let t = Instant::now();
        drop(w);
        assert!(t.elapsed() < Duration::from_secs(1), "stop took {:?}", t.elapsed());
        assert_eq!(exited.load(Ordering::Relaxed), 3);
        assert!(!dir.exists(), "session files left behind");
    }

    #[test]
    fn files_stay_until_a_straggling_worker_exits() {
        let (dir, session) = session("straggler");
        let stop = Arc::new(Stop::new().unwrap());
        let mut w = Workers::new(stop, session, Duration::from_millis(50));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        // Ignores stop, like a stuck driver call.
        w.spawn("stuck".into(), move || {
            let _ = release_rx.recv();
        })
        .unwrap();
        w.shutdown();
        w.shutdown(); // idempotent
        drop(w);
        assert!(dir.exists(), "deleted while a worker may still use it");
        release_tx.send(()).unwrap();
        let t = Instant::now();
        while dir.exists() && t.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!dir.exists(), "not deleted after the straggler exited");
    }
}

pub fn recordable_codecs(display_index: usize) -> Vec<VideoCodec> {
    crate::mf::init_thread();
    let adapter = list_displays().ok().and_then(|d| d.get(display_index).or_else(|| d.first()).map(|d| d.adapter_index));
    let Some(gpu) = adapter.and_then(|a| Gpu::for_adapter(a).ok()) else { return vec![VideoCodec::H264] };
    VideoCodec::ALL
        .into_iter()
        .filter(|&c| c == VideoCodec::H264 || (video::can_decode(c) && video::can_encode(&gpu, c)))
        .collect()
}
