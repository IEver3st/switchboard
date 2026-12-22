//! Preview playback across a project's segments, driven in the media helper
//! process (media_host.rs). This side keeps the same interface the editor
//! used when decoding ran in the window: it sends the project and commands,
//! shows the requested position at once, adopts the helper's position once
//! the helper has caught up, and copies the newest frame from the shared
//! frame section when the preview paints.
//!
//! Gains: the helper computes per-track gains from the project it was last
//! sent, which is re-sent whenever it changes (fader drags, mutes,
//! automation), so audio follows edits within a frame or two.
//!
//! The helper starts on the first seek or play and exits when this is
//! dropped. If it dies, the preview shows an error and the next seek or play
//! starts a new one.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use switchboard_media::{Frame, MediaInfo};
use switchboard_project::Project;
use windows::Win32::Foundation::HWND;

use crate::media_client::{self, FrameSection, Host};
use crate::media_host::{Cmd, Present};
use crate::preview_surface::{Placement, PreviewSurface};

/// Frames a requested preview size must hold before the helper is asked to
/// re-render at it (window resizes produce a new size every frame).
const SIZE_SETTLE_FRAMES: u32 = 2;

pub struct Playback {
    host: Option<Arc<Host>>,
    section: Option<FrameSection>,
    pub playing: bool,
    /// Output time in ms.
    pub out_ms: f64,
    /// Current segment index and source time.
    pub segment: usize,
    pub source_ms: f64,
    pub frozen: bool,
    pub volume: f32,
    pub muted: bool,
    pub error: Option<String>,
    /// Probe failures (the helper's errors are separate and come and go).
    probe_error: Option<String>,
    /// Bumped by every seek, play and pause; the helper's status is adopted
    /// only once it reports this generation.
    generation: u64,
    sent_project: Option<(Project, HashMap<String, PathBuf>)>,
    /// Settled preview size per clip, and the candidate being watched.
    sizes: HashMap<String, (u32, u32)>,
    size_candidate: Option<(String, (u32, u32), u32)>,
    frame: Option<Arc<Frame>>,
    frame_seq: u64,
    repaint: egui::Context,
    window: Option<HWND>,
    surface: Option<PreviewSurface>,
    surface_shared: bool,
    surface_broken: bool,
    asked_present: Present,
    canvas: Option<(u32, u32)>,
    canvas_candidate: ((u32, u32), u32),
    /// Newest CPU frame when the picture last left the surface.
    left_surface_at: u64,
    surface_pass: u64,
}

impl Playback {
    pub fn new(ctx: &egui::Context, window: Option<HWND>) -> Playback {
        Playback {
            host: None,
            section: None,
            playing: false,
            out_ms: 0.0,
            segment: 0,
            source_ms: 0.0,
            frozen: false,
            volume: 1.0,
            muted: false,
            error: None,
            probe_error: None,
            generation: 0,
            sent_project: None,
            sizes: HashMap::new(),
            size_candidate: None,
            frame: None,
            frame_seq: 0,
            repaint: ctx.clone(),
            window,
            surface: None,
            surface_shared: false,
            surface_broken: false,
            asked_present: Present::default(),
            canvas: None,
            canvas_candidate: ((0, 0), 0),
            left_surface_at: 0,
            surface_pass: 0,
        }
    }

    /// Chooses how the picture reaches the screen for this pass. Returns true
    /// while the composition surface shows it, so nothing needs painting.
    pub fn present(&mut self, on_surface: bool, fast_status: bool, clip: [f32; 4], picture: [f32; 4], composed: Option<Option<&str>>) -> bool {
        let canvas = composed.map(|_| self.settled_canvas((clip[2] as u32, clip[3] as u32)));
        self.surface_pass = self.repaint.cumulative_pass_nr();
        let status = self.host.as_ref().filter(|h| h.alive()).and_then(|h| h.status()).unwrap_or_default();
        let want = on_surface && self.surface_shared && !self.surface_broken && !status.surface_failed;
        let wanted = Present { surface: want, fast_status, canvas, selected: composed.flatten().map(str::to_string) };
        if self.asked_present != wanted
            && let Some(h) = self.host.as_ref().filter(|h| h.alive())
        {
            if self.asked_present.surface && !want {
                self.left_surface_at = self.section.as_ref().map_or(0, |s| s.view().latest());
            }
            h.send(&Cmd::Present(wanted.clone()));
            self.asked_present = wanted;
        }
        let Some(surface) = &mut self.surface else { return false };
        match status.surface {
            Some(pixels) if want => {
                let picture = if status.composed { clip } else { picture };
                if let Err(e) = surface.show(Placement { clip, picture, pixels }) {
                    switchboard_log::log!("preview surface unavailable, drawing frames instead: {e:#}");
                    self.surface_broken = true;
                    surface.hide();
                    self.repaint.request_repaint();
                    return false;
                }
            }
            _ if want => {}
            _ => {
                let arrived = self.section.as_ref().is_some_and(|s| s.view().latest() > self.left_surface_at);
                if arrived || status.surface_failed || self.surface_broken || self.host.is_none() {
                    surface.hide();
                }
            }
        }
        surface.visible()
    }

    fn settled_canvas(&mut self, size: (u32, u32)) -> (u32, u32) {
        if self.canvas_candidate.0 == size {
            self.canvas_candidate.1 += 1;
        } else {
            self.canvas_candidate = (size, 1);
        }
        if self.canvas != Some(size) {
            if self.canvas.is_none() || self.canvas_candidate.1 >= SIZE_SETTLE_FRAMES {
                self.canvas = Some(size);
            } else {
                self.repaint.request_repaint();
            }
        }
        self.canvas.unwrap_or(size)
    }

    /// Hides the surface when the preview wasn't drawn in this pass.
    pub fn end_pass(&mut self) {
        if self.surface_pass != self.repaint.cumulative_pass_nr()
            && let Some(s) = &mut self.surface
        {
            s.hide();
        }
    }

    pub fn on_surface(&self) -> bool {
        self.surface.as_ref().is_some_and(PreviewSurface::visible)
    }

    /// The live helper, starting one (and bringing it up to date) if there
    /// is none or the last one died.
    fn host(&mut self, project: &Project, paths: &HashMap<String, PathBuf>) -> Option<Arc<Host>> {
        if let Some(h) = self.host.as_ref().filter(|h| h.alive()) {
            return Some(h.clone());
        }
        self.host = None;
        let started = media_client::shared().and_then(|h| {
            if self.section.is_none() {
                self.section = Some(FrameSection::create()?);
            }
            h.share_frames(self.section.as_ref().unwrap())?;
            Ok(h)
        });
        let h = match started {
            Ok(h) => h,
            Err(e) => {
                self.error = Some(format!("Couldn't start the preview: {e:#}"));
                return None;
            }
        };
        h.set_repaint(Some(self.repaint.clone()));
        self.share_surface(&h);
        h.send(&Cmd::Volume { volume: self.volume, muted: self.muted });
        for (clip_id, &(width, height)) in &self.sizes {
            h.send(&Cmd::Size { clip_id: clip_id.clone(), width, height });
        }
        self.sent_project = None;
        // A new helper starts from scratch: its first status replaces the
        // dead one's error.
        self.error = self.probe_error.clone();
        self.host = Some(h.clone());
        self.sync_project(project, paths);
        Some(h)
    }

    fn share_surface(&mut self, h: &Host) {
        self.surface_shared = false;
        self.asked_present = Present::default();
        let Some(window) = self.window.filter(|_| !self.surface_broken) else { return };
        self.surface = None;
        let shared = PreviewSurface::create(window).and_then(|s| {
            h.share_surface(s.handle())?;
            Ok(s)
        });
        match shared {
            Ok(s) => {
                self.surface = Some(s);
                self.surface_shared = true;
                let wanted = Present { surface: true, ..Present::default() };
                h.send(&Cmd::Present(wanted.clone()));
                self.asked_present = wanted;
            }
            Err(e) => {
                switchboard_log::log!("preview surface unavailable, drawing frames instead: {e:#}");
                self.surface_broken = true;
            }
        }
    }

    /// Sends the project when it changed since the helper last saw it.
    fn sync_project(&mut self, project: &Project, paths: &HashMap<String, PathBuf>) {
        let Some(h) = &self.host else { return };
        if self.sent_project.as_ref().is_some_and(|(p, ps)| p == project && ps == paths) {
            return;
        }
        h.send(&Cmd::Project { project: Box::new(project.clone()), paths: paths.clone() });
        self.sent_project = Some((project.clone(), paths.clone()));
    }

    /// Moves the playhead to output time `t` and shows that frame.
    pub fn seek(&mut self, project: &Project, paths: &HashMap<String, PathBuf>, t: f64, exact: bool) {
        self.out_ms = t.clamp(0.0, project.duration_ms as f64);
        if let Some((i, src, frozen)) = project.locate(self.out_ms) {
            self.segment = i;
            self.source_ms = src;
            self.frozen = frozen;
        }
        self.generation += 1;
        let Some(h) = self.host(project, paths) else {
            self.playing = false;
            return;
        };
        self.sync_project(project, paths);
        h.send(&Cmd::Seek { generation: self.generation, out_ms: self.out_ms, exact, playing: self.playing });
    }

    pub fn play(&mut self, project: &Project, paths: &HashMap<String, PathBuf>) {
        if self.out_ms >= project.duration_ms as f64 - 1.0 {
            self.out_ms = 0.0;
        }
        self.playing = true;
        self.seek(project, paths, self.out_ms, true);
    }

    pub fn pause(&mut self) {
        self.playing = false;
        self.generation += 1;
        if let Some(h) = self.host.as_ref().filter(|h| h.alive()) {
            h.send(&Cmd::Pause { generation: self.generation });
        }
    }

    pub fn set_volume(&mut self, v: f32, muted: bool) {
        self.volume = v;
        self.muted = muted;
        if let Some(h) = self.host.as_ref().filter(|h| h.alive()) {
            h.send(&Cmd::Volume { volume: v, muted });
        }
    }

    /// Follows the helper's clock and keeps it up to date with edits. Call
    /// once per frame while the editor is visible. Never waits on the helper.
    pub fn tick(&mut self, project: &Project, paths: &HashMap<String, PathBuf>) {
        let Some(h) = self.host.clone() else { return };
        if !h.alive() {
            self.host = None;
            self.surface = None;
            self.surface_shared = false;
            self.playing = false;
            self.error = Some("The preview stopped unexpectedly. Seek or press Play to restart it.".into());
            return;
        }
        // Edits (levels, mutes, automation, trims) reach the audio here.
        self.sync_project(project, paths);
        self.error = h.error().or_else(|| self.probe_error.clone());
        if let Some(s) = h.status()
            && s.generation == self.generation
        {
            self.playing = s.playing;
            self.out_ms = s.out_ms;
            self.segment = s.segment;
            self.source_ms = s.source_ms;
            self.frozen = s.frozen;
        }
        // No repaint request here: the helper's status events repaint once
        // per new frame or state change, and nothing at all while paused.
    }

    /// The newest decoded frame. Copies it out of the shared section only
    /// when the helper has published a new one.
    pub fn frame(&mut self) -> Option<Arc<Frame>> {
        let Some(section) = &self.section else { return self.frame.clone() };
        let view = section.view();
        if view.latest() != self.frame_seq {
            // Reuse the previous buffer when nothing else holds it.
            let mut buf = self.frame.take().and_then(|f| Arc::try_unwrap(f).ok()).map(|f| f.rgba).unwrap_or_default();
            match view.read(self.frame_seq, &mut buf) {
                Some(m) => {
                    self.frame_seq = m.seq;
                    self.frame = Some(Arc::new(Frame { source_ms: m.source_ms, width: m.width, height: m.height, rgba: buf }));
                }
                None => {
                    // Mid-write: try again next paint.
                    self.repaint.request_repaint();
                }
            }
        }
        self.frame.clone()
    }

    /// Identifies the frame `frame()` returns (changes with every new frame).
    pub fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    pub fn frame_ms(&self) -> Option<f64> {
        self.frame.as_ref().map(|f| f.source_ms)
    }

    /// Asks for frames of exactly `w x h` for `clip_id` once the size has
    /// held for a couple of frames.
    pub fn request_size(&mut self, clip_id: &str, w: u32, h: u32) {
        let size = (w.max(2), h.max(2));
        match &mut self.size_candidate {
            Some((c, s, n)) if c == clip_id && *s == size => *n += 1,
            _ => self.size_candidate = Some((clip_id.to_string(), size, 1)),
        }
        let settled = self.size_candidate.as_ref().is_some_and(|(_, _, n)| *n >= SIZE_SETTLE_FRAMES);
        if !settled {
            self.repaint.request_repaint();
            return;
        }
        if self.sizes.get(clip_id) == Some(&size) {
            return;
        }
        self.sizes.insert(clip_id.to_string(), size);
        if let Some(h) = self.host.as_ref().filter(|h| h.alive()) {
            h.send(&Cmd::Size { clip_id: clip_id.to_string(), width: size.0, height: size.1 });
        }
    }

    /// A clip's media facts, read from its index (no decoder involved).
    pub fn ensure_info(&mut self, clip_id: &str, path: &PathBuf) -> Option<MediaInfo> {
        match switchboard_media::probe(path) {
            Ok(info) => {
                self.probe_error = None;
                Some(info)
            }
            Err(e) => {
                self.probe_error = Some(format!("Couldn't open {clip_id}: {e:#}"));
                self.error = self.probe_error.clone();
                None
            }
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        // Release the players now; the helper exits once no one holds it.
        if let Some(h) = self.host.take()
            && h.alive()
        {
            h.send(&Cmd::Close);
        }
    }
}
